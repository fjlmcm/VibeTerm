// 更新页 — 软件版本检查、自动检查开关与用户触发的下载安装。
import { type Component, Show, createSignal, onMount } from "solid-js";
import { Package, RefreshCw, Download, Check } from "lucide-solid";
import { ipc, t } from "@vibeterm/ui-core";
import { getVersion } from "@tauri-apps/api/app";
import { check, type Update } from "@tauri-apps/plugin-updater";
import { relaunch } from "@tauri-apps/plugin-process";

const RELEASES_URL = "https://github.com/fjlmcm/VibeTerm/releases";

const card = (): Record<string, string> => ({
  background: "var(--color-bg)",
  border: "1px solid var(--color-border)",
  "border-radius": "10px",
  padding: "18px 18px",
});

const sectionTitle = (): Record<string, string> => ({
  display: "flex",
  "align-items": "center",
  gap: "7px",
  "font-size": "14px",
  "font-weight": "600",
  color: "var(--color-text)",
  margin: "0 0 4px 0",
});

const btn = (primary?: boolean): Record<string, string> => ({
  display: "inline-flex",
  "align-items": "center",
  gap: "6px",
  padding: "7px 14px",
  "font-size": "13px",
  "font-weight": "500",
  background: primary ? "var(--color-accent)" : "var(--color-surface)",
  color: primary ? "var(--color-bg)" : "var(--color-text)",
  border: primary ? "none" : "1px solid var(--color-border)",
  "border-radius": "7px",
  cursor: "pointer",
});

const note = (): Record<string, string> => ({
  "font-size": "11px",
  color: "var(--color-text-2)",
  "line-height": "1.5",
  margin: "10px 0 0 0",
});

export const UpdateTab: Component = () => {
  const [version, setVersion] = createSignal("");

  // ---- 软件更新 ----
  // updater 插件 check():只拉 latest.json 比对版本(不上传、零遥测);null = 已是最新。
  const [appState, setAppState] = createSignal<"idle" | "checking" | "done" | "error">("idle");
  const [update, setUpdate] = createSignal<Update | null>(null);
  const [appErr, setAppErr] = createSignal("");

  const checkApp = async () => {
    setAppState("checking");
    setAppErr("");
    try {
      setUpdate(await check());
      setAppState("done");
    } catch (e) {
      setAppErr(ipc.formatIpcError(e));
      setAppState("error");
    }
  };

  // ---- 应用内下载并安装(Sparkle 等价物)----
  // 🔴 零侵入:downloadAndInstall() 仅在此函数(用户点按钮)里调用,无启动期/后台自动触发。
  // updater 用 minisign 校验签名后原地更新;失败则回退到「打开下载页」。
  const [installState, setInstallState] =
    createSignal<"idle" | "downloading" | "installing" | "done" | "error">("idle");
  const [downloadPct, setDownloadPct] = createSignal(0);

  const downloadAndInstall = async () => {
    const u = update();
    if (!u) return;
    setInstallState("downloading");
    setDownloadPct(0);
    try {
      let total = 0;
      let downloaded = 0;
      await u.downloadAndInstall((event) => {
        switch (event.event) {
          case "Started":
            total = event.data.contentLength ?? 0;
            break;
          case "Progress":
            downloaded += event.data.chunkLength;
            if (total > 0) setDownloadPct(Math.min(100, Math.round((downloaded / total) * 100)));
            break;
          case "Finished":
            setInstallState("installing");
            break;
        }
      });
      setInstallState("done");
      await relaunch();
    } catch (e) {
      console.error("[update] downloadAndInstall", e);
      setInstallState("error");
    }
  };

  // ---- 启动自动检查开关 + 安装前"运行中"护栏 ----
  // 初始值对齐后端 Config::default().auto_check_updates === false,避免加载前闪一下勾选态
  const [autoCheck, setAutoCheck] = createSignal(false);
  const [confirmInstall, setConfirmInstall] = createSignal(false);
  const [runningCount, setRunningCount] = createSignal(0);

  const toggleAutoCheck = async (v: boolean) => {
    setAutoCheck(v);
    try {
      await ipc.setAutoCheckUpdates(v);
    } catch (e) {
      console.error("[update] setAutoCheckUpdates", e);
    }
  };

  // 点"下载并安装":若有终端正在运行(running / waiting_input),先确认再装,防打断 agent。
  const requestInstall = async () => {
    if (!confirmInstall()) {
      try {
        const tasks = await ipc.listTasks();
        const n = tasks.filter(
          (t) => t.status === "running" || t.status === "waiting_input",
        ).length;
        if (n > 0) {
          setRunningCount(n);
          setConfirmInstall(true);
          return;
        }
      } catch (e) {
        console.error("[update] listTasks", e);
      }
    }
    setConfirmInstall(false);
    await downloadAndInstall();
  };

  onMount(async () => {
    try {
      setVersion(await getVersion());
    } catch {
      /* ignore */
    }
    // 读自动检查开关;若开,进页面主动查一次(展示当前状态)。
    try {
      const cfg = await ipc.getConfig();
      setAutoCheck(cfg.auto_check_updates);
      if (cfg.auto_check_updates) void checkApp();
    } catch (e) {
      console.error("[update] getConfig", e);
    }
  });

  return (
    <div style={{ display: "flex", "flex-direction": "column", gap: "18px", "max-width": "760px" }}>
      {/* ===== 软件更新 ===== */}
      <section style={card()}>
        <h3 style={sectionTitle()}>
          <Package size={15} /> {t("update.app.title")}
        </h3>
        <div style={{ "font-size": "12px", color: "var(--color-text-2)", "margin-bottom": "12px" }}>
          {t("update.app.current")}: <span style={{ "font-family": "var(--font-mono)", color: "var(--color-text)" }}>v{version()}</span>
        </div>

        <button data-testid="update-check-app" style={btn(true)} onClick={checkApp} disabled={appState() === "checking"}>
          <RefreshCw size={13} /> {appState() === "checking" ? t("update.app.checking") : t("update.app.check")}
        </button>

        <Show when={appState() === "done"}>
          <Show
            when={update()}
            fallback={
              <div style={{ "margin-top": "12px", "font-size": "13px", color: "var(--color-status-running, var(--color-accent))", display: "flex", "align-items": "center", gap: "6px" }}>
                <Check size={14} /> {t("update.app.up_to_date")}
              </div>
            }
          >
            <div style={{ "margin-top": "14px", padding: "12px 14px", background: "var(--color-accent-subtle)", "border-radius": "8px", border: "1px solid var(--color-accent)" }}>
              <div style={{ "font-size": "13px", "font-weight": "600", color: "var(--color-text)" }}>
                {t("update.app.new_version", { version: update()!.version })}
              </div>
              <Show when={update()!.body}>
                <pre style={{ margin: "8px 0 0 0", "font-size": "11px", color: "var(--color-text-2)", "white-space": "pre-wrap", "max-height": "160px", overflow: "auto", "font-family": "inherit" }}>
                  {update()!.body}
                </pre>
              </Show>
              <div style={{ display: "flex", gap: "8px", "align-items": "center", "flex-wrap": "wrap", "margin-top": "10px" }}>
                <button
                  data-testid="update-download-install"
                  style={btn(true)}
                  onClick={requestInstall}
                  disabled={installState() === "downloading" || installState() === "installing" || installState() === "done"}
                >
                  <Download size={13} />{" "}
                  {installState() === "downloading"
                    ? t("update.app.downloading", { pct: String(downloadPct()) })
                    : installState() === "installing"
                      ? t("update.app.installing")
                      : installState() === "done"
                        ? t("update.app.install_done")
                        : t("update.app.download_install")}
                </button>
                <button
                  data-testid="update-open-download"
                  style={btn(false)}
                  onClick={() => ipc.openExternal(`${RELEASES_URL}/tag/v${update()!.version}`).catch(console.error)}
                >
                  {t("update.app.open_download")}
                </button>
              </div>
              {/* 安装前护栏:有终端运行中 → 二次确认,防打断 agent(任务列表不丢,仅中断进程) */}
              <Show when={confirmInstall()}>
                <div style={{ "margin-top": "10px", padding: "10px 12px", background: "var(--color-surface)", border: "1px solid var(--color-status-waiting, #e5a23d)", "border-radius": "8px" }}>
                  <div style={{ "font-size": "12px", color: "var(--color-text)", "line-height": "1.5" }}>
                    {t("update.app.running_warn", { count: String(runningCount()) })}
                  </div>
                  <div style={{ display: "flex", gap: "8px", "margin-top": "8px" }}>
                    <button data-testid="update-install-anyway" style={btn(true)} onClick={requestInstall}>
                      {t("update.app.install_anyway")}
                    </button>
                    <button style={btn(false)} onClick={() => setConfirmInstall(false)}>
                      {t("dialog.cancel")}
                    </button>
                  </div>
                </div>
              </Show>
              <Show when={installState() === "error"}>
                <div style={{ "margin-top": "8px", "font-size": "12px", color: "var(--color-status-waiting, #e5a23d)" }}>
                  {t("update.app.install_error")}
                </div>
              </Show>
            </div>
          </Show>
        </Show>

        <Show when={appState() === "error"}>
          <div style={{ "margin-top": "12px", "font-size": "12px", color: "var(--color-status-waiting, #e5a23d)" }}>
            {t("update.app.error")}
            <Show when={appErr()}>
              <span style={{ color: "var(--color-text-2)", "margin-left": "6px", "font-family": "var(--font-mono)", "font-size": "11px" }}>{appErr()}</span>
            </Show>
          </div>
        </Show>

        <p style={note()}>{t("update.app.note")}</p>

        {/* 启动自动检查开关(默认开;关闭后开箱完全不主动联网) */}
        <label style={{ display: "flex", "align-items": "flex-start", gap: "8px", "margin-top": "12px", cursor: "pointer" }}>
          <input
            data-testid="update-auto-check"
            type="checkbox"
            checked={autoCheck()}
            onChange={(e) => toggleAutoCheck(e.currentTarget.checked)}
            style={{ "margin-top": "2px" }}
          />
          <span style={{ "font-size": "12px", color: "var(--color-text)" }}>
            {t("update.app.auto_check")}
            <span style={{ display: "block", "font-size": "11px", color: "var(--color-text-2)", "margin-top": "2px" }}>
              {t("update.app.auto_check_hint")}
            </span>
          </span>
        </label>
      </section>
    </div>
  );
};
