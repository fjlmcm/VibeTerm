// 自定义标题栏(替代 Windows / macOS 原生)
//
// - drag region 用 data-tauri-drag-region(Tauri 2 原生支持)
// - min / max / close 按钮调 WebviewWindow.current()
// - 颜色用主题变量,跟应用一致
// - macOS 上 traffic lights 已在左上(决定下次再做)

import { type Component, type JSX, createSignal, onCleanup, onMount } from "solid-js";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { Minus, Square, X } from "lucide-solid";
import { t } from "../i18n";
import { isMacPlatform, isWindowsPlatform } from "../keybindings";
import { flushScrollbackNow } from "../scrollback";

export interface TitlebarProps {
  /** 标题(中间区,可选 — 留空则不渲染文字)*/
  title?: string;
  /** 左侧区(放 app 名 / breadcrumb 等)*/
  left?: JSX.Element;
  /** 中间附加(放 banner / status 等)*/
  center?: JSX.Element;
  /** 右侧 action 区(主窗的 settings 按钮等);macOS 上紧贴右边,Win 上排在 min/max/close 左侧 */
  right?: JSX.Element;
}

export const Titlebar: Component<TitlebarProps> = (props) => {
  // macOS 用原生 titleBar Overlay(traffic lights 由系统画在左上),
  // 我们的自渲按钮 + 左侧 padding 都按平台分支
  const isMac = isMacPlatform();
  const win = getCurrentWindow();
  const [maximized, setMaximized] = createSignal(false);

  const sync = async () => {
    try {
      setMaximized(await win.isMaximized());
    } catch {
      /* ignore */
    }
  };

  // onCleanup 在同步上下文注册(await 之后注册会被 Solid 丢弃);句柄在 await 后赋值。
  let disposed = false;
  let unlisten: (() => void) | null = null;
  onCleanup(() => {
    disposed = true;
    unlisten?.();
    unlisten = null;
  });
  onMount(async () => {
    await sync();
    if (disposed) return;
    try {
      const fn = await win.onResized(() => sync());
      if (typeof fn === "function") {
        if (disposed) fn();
        else unlisten = fn;
      }
    } catch {
      /* mock 或 webview 未就绪时忽略 */
    }
  });

  const onMinimize = () => win.minimize().catch(() => {});
  const onMaximize = async () => {
    try {
      if (await win.isMaximized()) await win.unmaximize();
      else await win.maximize();
    } catch {
      /* ignore */
    }
    void sync();
  };
  const onClose = async () => {
    if (isWindowsPlatform()) {
      // Windows 退出时 pagehide/beforeunload 往往来不及完成异步 IPC,关闭前尽力落盘(超时兜底不阻塞关闭)
      await Promise.race([
        flushScrollbackNow(),
        new Promise<void>((r) => setTimeout(r, 300)),
      ]);
    }
    win.close().catch(() => {});
  };

  return (
    <div
      data-tauri-drag-region="deep"
      data-testid="titlebar"
      style={{
        display: "flex",
        "align-items": "center",
        height: "32px",
        background: "var(--color-surface)",
        "border-bottom": "1px solid var(--color-border)",
        "user-select": "none",
        "flex-shrink": 0,
        overflow: "hidden",
        // macOS:traffic lights 在左上 ~78px 区域,让出位置避免被覆盖
        "padding-left": isMac ? "78px" : "0",
      }}
    >
      <div
        style={{
          display: "flex",
          "align-items": "center",
          gap: "8px",
          padding: "0 12px",
          color: "var(--color-text)",
          "font-size": "12px",
          "font-weight": 600,
          "min-width": 0,
          overflow: "hidden",
          "white-space": "nowrap",
          "text-overflow": "ellipsis",
        }}
      >
        {props.left}
      </div>
      <div
        style={{
          flex: 1,
          "min-width": 0,
          overflow: "hidden",
          "white-space": "nowrap",
          "text-overflow": "ellipsis",
          "text-align": "center",
          color: "var(--color-text-2)",
          "font-size": "12px",
        }}
      >
        {props.center ?? props.title}
      </div>
      {props.right ? (
        <div
          data-testid="titlebar-right"
          style={{
            display: "flex",
            "align-items": "center",
            gap: "4px",
            padding: "0 8px",
            "flex-shrink": 0,
          }}
        >
          {props.right}
        </div>
      ) : null}
      {/* macOS 走原生 traffic lights,不渲我们的 Win 按钮 */}
      {isMac ? null : (
        <div style={{ display: "flex", "align-items": "stretch", "flex-shrink": 0 }}>
          <WinBtn onClick={onMinimize} title={t("titlebar.minimize")}>
            <Minus size={12} />
          </WinBtn>
          <WinBtn onClick={onMaximize} title={maximized() ? t("titlebar.restore") : t("titlebar.maximize")}>
            {maximized() ? <RestoreIcon /> : <Square size={10} />}
          </WinBtn>
          <WinBtn onClick={() => void onClose()} danger title={t("titlebar.close")}>
            <X size={12} />
          </WinBtn>
        </div>
      )}
    </div>
  );
};

const RestoreIcon: Component = () => (
  <svg
    width="10"
    height="10"
    viewBox="0 0 10 10"
    fill="none"
    stroke="currentColor"
    stroke-width="1.1"
    aria-hidden="true"
  >
    <rect x="1" y="3" width="6" height="6" rx="0.5" />
    <path d="M3 3V1.5C3 1.22 3.22 1 3.5 1H8.5C8.78 1 9 1.22 9 1.5V6.5C9 6.78 8.78 7 8.5 7H7" />
  </svg>
);

const WinBtn: Component<{
  onClick: () => void;
  title: string;
  danger?: boolean;
  children: JSX.Element;
}> = (p) => {
  const [hover, setHover] = createSignal(false);
  return (
    <button
      type="button"
      onClick={() => p.onClick()}
      onMouseEnter={() => setHover(true)}
      onMouseLeave={() => setHover(false)}
      title={p.title}
      style={{
        background: hover()
          ? p.danger
            ? "#e81123"
            : "var(--color-accent-subtle)"
          : "transparent",
        color: hover() && p.danger ? "#fff" : "var(--color-text-2)",
        border: "none",
        width: "44px",
        height: "32px",
        display: "flex",
        "align-items": "center",
        "justify-content": "center",
        cursor: "pointer",
        outline: "none",
      }}
    >
      {p.children}
    </button>
  );
};
