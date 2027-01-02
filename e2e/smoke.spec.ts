// P0 smoke flows & regression tests (architecture §I4)
//
// 假定:VibeTerm dev server 已启动在 http://localhost:1420
// 这些测试在 vanilla browser 跑 Web 层(Tauri runtime 由 mock 替代) —
// 主要看 UI 装配、键盘路径、组件可见性、IPC 契约一致性与无未捕获异常。

import { test, expect, type Page } from "@playwright/test";

const MAC_UA =
  "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const WIN_UA =
  "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

interface MockWindow extends Window {
  __TAURI_INTERNALS__?: {
    invoke: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
    transformCallback: (cb: (...args: unknown[]) => unknown, once?: boolean) => number;
    unregisterCallback?: (id: number) => void;
    metadata: {
      currentWindow: { label: string };
      currentWebview: { label: string; windowLabel: string };
    };
  };
  __TAURI_EVENT_PLUGIN_INTERNALS__?: {
    unregisterListener: (event: string, eventId: number) => void;
  };
  __emitTauriEvent__?: (event: string, payload: unknown) => void;
  __ptyWrites__?: number[][];
  __ptyResizes__?: [number, number][];
  __resizeInflight__?: boolean;
  __resizeOverlaps__?: number;
  __clipboardWrites__?: string[];
  __pasteCalls__?: number;
  __webglLoseContextCalls__?: number;
  __openExternalCalls__?: string[];
  __openConfigDirCalls__?: number;
}

const pageErrors = new WeakMap<Page, string[]>();

function attachErrorCollectors(page: Page) {
  const errors: string[] = [];
  pageErrors.set(page, errors);
  page.on("pageerror", (err) => {
    errors.push(`pageerror: ${err.stack ?? err.message}`);
  });
  page.on("console", (msg) => {
    if (msg.type() === "error") {
      errors.push(`console.error: ${msg.text()}`);
    }
  });
}

/** Tauri runtime mock —— 严格匹配 @vibeterm/ipc-types 生成契约，并模拟事件总线与 unlisten。 */
async function installTauriMock(page: Page) {
  await page.addInitScript(() => {
    let nextEventId = 1;
    let nextCallbackId = 1;
    let nextTermId = 1;
    const callbacks = new Map<number, (...args: unknown[]) => unknown>();
    const listeners = new Map<number, { event: string; cb: (...args: unknown[]) => unknown }>();

    const fakeTheme = {
      schema_version: 1,
      id: "vibe",
      name: "Vibe",
      appearance: "dark",
      author: "VibeTerm",
      shell: {
        background: "#0d0e14",
        surface: "#161821",
        border: "#252836",
        text_primary: "#e6e8ed",
        text_secondary: "#8b91a3",
        accent: "#7c9cff",
        accent_subtle: "#3e4a7a",
        status_running: "#7cb3ff",
        status_waiting: "#ffb86c",
        status_idle: "#525569",
      },
      terminal: {
        background: "#0d0e14",
        foreground: "#e6e8ed",
        cursor: "#7c9cff",
        selection_bg: "#2a3050",
        black: "#1a1c25",
        red: "#ff6b81",
        green: "#9eea6a",
        yellow: "#ffd866",
        blue: "#7c9cff",
        magenta: "#c792ea",
        cyan: "#62d6e8",
        white: "#cfd2da",
        bright_black: "#3a3d4a",
        bright_red: "#ff7b91",
        bright_green: "#aeea7a",
        bright_yellow: "#ffe276",
        bright_blue: "#8cacff",
        bright_magenta: "#d7a2fa",
        bright_cyan: "#72e6f8",
        bright_white: "#e6e8ed",
      },
    };

    const defaultKeybindings = {
      schema_version: 1,
      bindings: [
        { command: "command_palette", keys: "Mod+K", when: null },
        { command: "open_settings", keys: "Mod+,", when: null },
        { command: "new_task", keys: "Mod+N", when: null },
        { command: "new_terminal", keys: "Mod+T", when: null },
        { command: "close_terminal", keys: "Mod+W", when: null },
        { command: "next_task", keys: "Mod+]", when: null },
        { command: "prev_task", keys: "Mod+[", when: null },
        { command: "jump_attention_task", keys: "Mod+Shift+U", when: null },
        { command: "jump_last_task", keys: "Mod+Shift+J", when: null },
        { command: "split_horizontal", keys: "Mod+D", when: null },
        { command: "split_vertical", keys: "Mod+Shift+D", when: null },
        { command: "close_split", keys: "Mod+Shift+W", when: null },
        { command: "focus_split_left", keys: "Alt+Shift+ArrowLeft", when: null },
        { command: "focus_split_right", keys: "Alt+Shift+ArrowRight", when: null },
        { command: "focus_split_up", keys: "Alt+Shift+ArrowUp", when: null },
        { command: "focus_split_down", keys: "Alt+Shift+ArrowDown", when: null },
        { command: "toggle_split_zoom", keys: "Ctrl+Shift+Enter", when: null },
        { command: "font_size_up", keys: "Mod+=", when: null },
        { command: "font_size_down", keys: "Mod+-", when: null },
        { command: "font_size_reset", keys: "Mod+0", when: null },
        { command: "find_in_terminal", keys: "Mod+F", when: null },
        { command: "jump_prev_prompt", keys: "Ctrl+Shift+ArrowUp", when: null },
        { command: "jump_next_prompt", keys: "Ctrl+Shift+ArrowDown", when: null },
        { command: "quick_select", keys: "Ctrl+Shift+H", when: null },
        { command: "scroll_to_bottom", keys: "Mod+End", when: null },
        { command: "prompt_picker", keys: "DoubleTap+Mod", when: null },
      ],
    };

    const defaults: Record<string, unknown> = {
      get_config: {
        schema_version: 1,
        active_theme: "vibe",
        shell_integration: true,
        auto_check_updates: false,
        agent_bridge: true,
        new_task_position: "bottom",
        max_concurrent_workers: 6,
      },
      set_agent_bridge: null,
      set_new_task_position: null,
      set_max_concurrent_workers: null,
      cleanup_done_workers: 0,
      resolve_dropped_folder: null,
      get_theme: fakeTheme,
      list_themes: [fakeTheme],
      list_tasks: [],
      get_active_task: null,
      detect_ai_clis: [
        { name: "claude", installed: false, path: null },
        { name: "codex", installed: false, path: null },
        { name: "agy", installed: false, path: null },
        { name: "grok", installed: false, path: null },
      ],
      get_keybindings: defaultKeybindings,
      get_default_keybindings: defaultKeybindings,
      get_env_file: {
        schema_version: 1,
        env: {},
        proxy: null,
        clipboard_images: null,
      },
      get_prompts: { schema_version: 1, prompts: [] },
      get_actions: { schema_version: 1, actions: [] },
      list_layouts: [],
      load_scrollback: {},
      save_scrollback: null,
      notify_permission: "granted",
      request_notify_permission: "granted",
      get_notify_prefs: {
        schema_version: 1,
        enabled: true,
        events: {
          waiting_input: { enabled: true, sound: null },
          done: { enabled: true, sound: null },
        },
        quiet_hours: { enabled: false, start: "22:00", end: "08:00" },
        notify_focused_other_task: false,
        dock_badge_unseen: true,
        persistent_unseen_sound: false,
        persistent_remind_secs: 30,
      },
      get_statusline_config: {
        schema_version: 3,
        use_theme_colors: true,
        profiles: {
          default: {
            display_name: "Terminal",
            items: ["current-dir", "git-branch"],
          },
          agy: {
            display_name: "Antigravity",
            items: ["current-dir", "agy-model", "agy-effort", "agy-ctx", "agy-burn-rate"],
          },
          grok: {
            display_name: "Grok",
            items: ["current-dir", "grok-model", "grok-effort", "grok-ctx"],
          },
        },
      },
      list_builtin_sounds: [],
      get_clipboard_images_dir: "/tmp/vibeterm-clipboard-images",
      open_config_dir: null,
      terminal_size: [24, 80],
      get_terminal_cwd: null,
      detect_agent_for_terminal: null,
      get_claude_usage_cache: null,
      get_claude_session: null,
      get_codex_session: null,
      get_agy_session: null,
      get_grok_session: null,
      get_agy_session_by_cwd: null,
      get_grok_session_by_cwd: null,
      get_claude_plan: null,
      get_claude_tokens_today: 0,
      git_diff: { source: "unstaged", base: null, raw: "", truncated: false },
    };

    const w = window as MockWindow;
    w.__TAURI_EVENT_PLUGIN_INTERNALS__ = {
      unregisterListener: (_event: string, eventId: number) => {
        listeners.delete(eventId);
      },
    };
    w.__emitTauriEvent__ = (event: string, payload: unknown) => {
      for (const [id, entry] of listeners.entries()) {
        if (entry.event === event) {
          entry.cb({ event, id, payload });
        }
      }
    };
    w.__TAURI_INTERNALS__ = {
      invoke: (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "plugin:event|listen") {
          const eventId = nextEventId++;
          const event = String(args?.event ?? "");
          const handlerId = args?.handler;
          const cb = typeof handlerId === "number" ? callbacks.get(handlerId) : undefined;
          if (cb) listeners.set(eventId, { event, cb });
          return Promise.resolve(eventId);
        }
        if (cmd === "plugin:event|unlisten") {
          const eventId = Number(args?.eventId ?? 0);
          listeners.delete(eventId);
          return Promise.resolve(null);
        }
        if (cmd && cmd.startsWith("plugin:event|")) return Promise.resolve(nextEventId++);
        if (cmd === "spawn_terminal_in_task") {
          return Promise.resolve({ terminal_id: nextTermId++, sink_id: null, created: true });
        }
        if (cmd in defaults) return Promise.resolve(defaults[cmd]);
        return Promise.resolve(null);
      },
      transformCallback: (cb: (...args: unknown[]) => unknown) => {
        const cid = nextCallbackId++;
        callbacks.set(cid, cb);
        return cid;
      },
      unregisterCallback: (id: number) => {
        callbacks.delete(id);
      },
      // @tauri-apps/api 2.11+ 的 getCurrentWindow/getCurrentWebview 同步读这里,
      // 缺了会在 Titlebar mount 时直接抛 TypeError 整页白屏。
      metadata: {
        currentWindow: { label: "main" },
        currentWebview: { label: "main", windowLabel: "main" },
      },
    };
  });
}

// ===== 终端 PTY / 剪贴板捕获辅助 =====
// stub list_tasks + spawn_terminal_in_task,
// 把 write_pty 的字节捕获到 window.__ptyWrites__、resize_pty 捕获到
// window.__ptyResizes__ 供断言。resize_pty 人为延迟 30ms resolve 并记录
// in-flight 重叠次数(__resizeOverlaps__):前端串行化正确时恒为 0。
async function installTerminalWithPtyCapture(
  page: Page,
  opts?: { taskName?: string; cwd?: string | null },
) {
  const taskName = opts?.taskName ?? "ime";
  const cwd = opts?.cwd ?? null;
  await page.addInitScript(
    ({ name, taskCwd }) => {
      const w = window as MockWindow;
      w.__ptyWrites__ = [];
      w.__ptyResizes__ = [];
      w.__resizeInflight__ = false;
      w.__resizeOverlaps__ = 0;
      const internals = w.__TAURI_INTERNALS__!;
      const orig = internals.invoke;
      internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") {
          return Promise.resolve([
            {
              id: 1,
              name,
              cwd: taskCwd,
              status: "idle",
              terminal_ids: [],
              location: { kind: "MainWorkspace" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            },
          ]);
        }
        if (cmd === "spawn_terminal_in_task") {
          return Promise.resolve({ terminal_id: 1, sink_id: null });
        }
        if (cmd === "write_pty") {
          w.__ptyWrites__!.push(args!.data as number[]);
          return Promise.resolve(null);
        }
        if (cmd === "resize_pty") {
          if (w.__resizeInflight__) w.__resizeOverlaps__! += 1;
          w.__resizeInflight__ = true;
          w.__ptyResizes__!.push([args!.rows as number, args!.cols as number]);
          return new Promise((resolve) =>
            setTimeout(() => {
              w.__resizeInflight__ = false;
              resolve(null);
            }, 30),
          );
        }
        return orig(cmd, args);
      };
    },
    { name: taskName, taskCwd: cwd },
  );
}

async function installClipboardMock(page: Page, pasteText = "pasted-from-clipboard") {
  await page.addInitScript((text) => {
    const w = window as MockWindow;
    w.__clipboardWrites__ = [];
    w.__pasteCalls__ = 0;
    const orig = w.__TAURI_INTERNALS__!.invoke;
    w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
      if (cmd === "write_clipboard_text") {
        w.__clipboardWrites__!.push(args!.text as string);
        return Promise.resolve(null);
      }
      if (cmd === "paste_clipboard") {
        w.__pasteCalls__ = (w.__pasteCalls__ ?? 0) + 1;
        return Promise.resolve({ kind: "text", text });
      }
      return orig(cmd, args);
    };
  }, pasteText);
}

const decodedPtyWrites = (page: Page) =>
  page.evaluate(() => {
    const writes = (window as MockWindow).__ptyWrites__ ?? [];
    return writes.map((w) => new TextDecoder().decode(Uint8Array.from(w))).join("");
  });

test.describe("VibeTerm Web Smoke", () => {
  test.beforeEach(async ({ page }) => {
    attachErrorCollectors(page);
    await installTauriMock(page);
  });

  test.afterEach(async ({ page }) => {
    expect(pageErrors.get(page) ?? [], "unexpected pageerror or console.error").toEqual([]);
  });

  test("main 窗口加载 + header 显示 VibeTerm", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator("strong", { hasText: "VibeTerm" })).toBeVisible({
      timeout: 5000,
    });
  });

  test("Cmd+K 打开命令面板,Esc 关闭", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator("strong", { hasText: "VibeTerm" })).toBeVisible();
    const input = page.locator('[data-testid="palette-input"]');
    // header 可见 ≠ 全局 keydown 监听已注册(onMount 里一串 await 之后才 addEventListener),
    // 单次按键会与启动竞态 → 按键+断言整体重试,直到监听就位。
    await expect(async () => {
      await page.keyboard.press("Control+k");
      await expect(input).toBeVisible({ timeout: 300 });
    }).toPass({ timeout: 5000 });
    await expect(input).toBeFocused();
    await expect(page.getByTestId("palette-item-cmd:open-stats")).toHaveCount(0);
    await page.keyboard.press("Escape");
    await expect(input).toBeHidden({ timeout: 2000 });
  });

  test("Cmd+, 打开设置面板", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator("strong", { hasText: "VibeTerm" })).toBeVisible();
    const settingsRoot = page.locator('[data-testid="settings-panel"]');
    await expect(async () => {
      await page.keyboard.press("Control+,");
      await expect(settingsRoot).toBeVisible({ timeout: 300 });
    }).toPass({ timeout: 5000 });
  });

  test("空任务态:显示 'create a task' 提示", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator("main")).toContainText(/create a task|创建任务|新建任务/i, {
      timeout: 5000,
    });
  });

  test("浮窗 entry 加载 + header 显示任务名与挂载终端", async ({ page }) => {
    await page.addInitScript(() => {
      const internals = (window as MockWindow).__TAURI_INTERNALS__!;
      const orig = internals.invoke;
      internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") {
          return Promise.resolve([
            {
              id: 1,
              name: "float-task",
              cwd: "/tmp/float",
              status: "running",
              terminal_ids: [1],
              location: { kind: "Floating", label: "floating-1" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            },
          ]);
        }
        if (cmd === "spawn_terminal_in_task") {
          return Promise.resolve({ terminal_id: 1, sink_id: 42 });
        }
        return orig(cmd, args);
      };
    });
    await page.goto("/floating.html?taskId=1");
    const header = page.locator('[data-testid="floating-header"]');
    await expect(header).toBeVisible({ timeout: 5000 });
    await expect(header).toContainText("float-task");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
  });

  test("AI CLI banner:全部未装时出现", async ({ page }) => {
    await page.goto("/");
    const banner = page.locator('[data-testid="cli-banner"]');
    await expect(banner).toBeVisible({ timeout: 3000 });
  });

  test("普通键盘输入:page.keyboard.type('Hello World') 单次到达 PTY(无空格或大写双发)", async ({
    page,
  }) => {
    // P0-2 回归:非 IME 普通按键也会触发 input(insertText)。onHostInputCapture 若未限定
    // 仅处理 IME keyCode 229 直提交路径,会把普通空格与大写字母双发到 PTY。
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await page.locator(".xterm-helper-textarea").focus();
    await page.keyboard.type("Hello World");
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toBe("Hello World");
    }).toPass({ timeout: 3000 });
    await page.waitForTimeout(200);
    expect(await decodedPtyWrites(page)).toBe("Hello World");
  });

  test("IME:全角标点直提交(keydown 229 + insertText,无 composition)一次到达 PTY", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await page.evaluate(() => {
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      const kd = new KeyboardEvent("keydown", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(kd, "keyCode", { get: () => 229 });
      ta.dispatchEvent(kd);
      ta.value += "《";
      ta.dispatchEvent(
        new InputEvent("input", { data: "《", inputType: "insertText", bubbles: true, composed: true }),
      );
      const ku = new KeyboardEvent("keyup", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(ku, "keyCode", { get: () => 229 });
      ta.dispatchEvent(ku);
    });
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("《");
    }).toPass({ timeout: 3000 });
    const once = await decodedPtyWrites(page);
    expect(once.split("《").length - 1).toBe(1);
  });

  test("IME:第三方输入法异步 insertText(keydown 后延迟落值)不丢字符", async ({ page }) => {
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await page.evaluate(async () => {
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      const kd = new KeyboardEvent("keydown", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(kd, "keyCode", { get: () => 229 });
      ta.dispatchEvent(kd);
      await new Promise((r) => setTimeout(r, 30));
      ta.value += "！";
      ta.dispatchEvent(
        new InputEvent("input", { data: "！", inputType: "insertText", bubbles: true, composed: true }),
      );
      const ku = new KeyboardEvent("keyup", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(ku, "keyCode", { get: () => 229 });
      ta.dispatchEvent(ku);
    });
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("！");
    }).toPass({ timeout: 3000 });
    const once = await decodedPtyWrites(page);
    expect(once.split("！").length - 1).toBe(1);
  });

  test("IME:insertText 落在 keyup 之后(快速连敲)不双发", async ({ page }) => {
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await page.evaluate(async () => {
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      const kd = new KeyboardEvent("keydown", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(kd, "keyCode", { get: () => 229 });
      ta.dispatchEvent(kd);
      const ku = new KeyboardEvent("keyup", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(ku, "keyCode", { get: () => 229 });
      ta.dispatchEvent(ku);
      await new Promise((r) => setTimeout(r, 30));
      ta.value += "。";
      ta.dispatchEvent(
        new InputEvent("input", { data: "。", inputType: "insertText", bubbles: true, composed: true }),
      );
    });
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("。");
    }).toPass({ timeout: 3000 });
    await page.waitForTimeout(300);
    const once = await decodedPtyWrites(page);
    expect(once.split("。").length - 1).toBe(1);
  });

  test("IME:composition 期间 Enter 不漏进 PTY,选词文本原子上屏", async ({ page }) => {
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await page.evaluate(() => {
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      ta.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true }));
      const kd = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
      Object.defineProperty(kd, "keyCode", { get: () => 13 });
      ta.dispatchEvent(kd);
      ta.value += "你好";
      ta.dispatchEvent(new CompositionEvent("compositionend", { data: "你好", bubbles: true }));
      ta.dispatchEvent(
        new InputEvent("input", {
          data: "你好",
          inputType: "insertFromComposition",
          bubbles: true,
          composed: true,
        }),
      );
    });
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("你好");
    }).toPass({ timeout: 3000 });
    expect(await decodedPtyWrites(page)).not.toContain("\r");
  });

  test("IME:标点键提交合成(compositionend 同一拍紧跟 insertText)中文与标点各到达一次", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await page.evaluate(() => {
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      ta.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true }));
      ta.dispatchEvent(new CompositionEvent("compositionupdate", { data: "zhongwen", bubbles: true }));
      ta.value += "中文";
      ta.dispatchEvent(new CompositionEvent("compositionend", { data: "中文", bubbles: true }));
      ta.dispatchEvent(
        new InputEvent("input", {
          data: "中文",
          inputType: "insertFromComposition",
          bubbles: true,
          composed: true,
        }),
      );
      const kd = new KeyboardEvent("keydown", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(kd, "keyCode", { get: () => 229 });
      ta.dispatchEvent(kd);
      ta.value += ",";
      ta.dispatchEvent(
        new InputEvent("input", { data: ",", inputType: "insertText", bubbles: true, composed: true }),
      );
      const ku = new KeyboardEvent("keyup", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(ku, "keyCode", { get: () => 229 });
      ta.dispatchEvent(ku);
    });
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("中文");
    }).toPass({ timeout: 3000 });
    await page.waitForTimeout(300);
    const all = await decodedPtyWrites(page);
    expect(all.split("中文").length - 1).toBe(1);
    expect(all.split(",").length - 1).toBe(1);
    expect(all).toContain("中文,");
  });

  test("Shift+Enter:普通模式发 ESC+CR (\\x1b\\r),Kitty 协议开启后原生发 CSI 13;2u", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    const pressShiftEnter = () =>
      page.evaluate(() => {
        const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
        ta.focus();
        ta.dispatchEvent(
          new KeyboardEvent("keydown", {
            key: "Enter",
            code: "Enter",
            shiftKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
        ta.dispatchEvent(
          new KeyboardEvent("keyup", {
            key: "Enter",
            code: "Enter",
            shiftKey: true,
            bubbles: true,
            cancelable: true,
          }),
        );
      });
    await pressShiftEnter();
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toBe("\x1b\r");
    }).toPass({ timeout: 3000 });

    await page.evaluate(async () => {
      const w = window as MockWindow;
      w.__ptyWrites__!.length = 0;
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void };
      };
      await new Promise<void>((r) => host.__vibeterm_term__.write("\x1b[>1u", r));
    });
    await pressShiftEnter();
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toBe("\x1b[13;2u");
    }).toPass({ timeout: 3000 });

    await page.evaluate(async () => {
      const w = window as MockWindow;
      w.__ptyWrites__!.length = 0;
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void };
      };
      await new Promise<void>((r) => host.__vibeterm_term__.write("\x1b[<u", r));
    });
    await pressShiftEnter();
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toBe("\x1b\r");
    }).toPass({ timeout: 3000 });
  });

  test("终端选区复制:Ctrl+Shift+C(非 macOS)写入剪贴板,普通 Ctrl+C 仍发 SIGINT", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page);
    await installClipboardMock(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void; selectAll: () => void };
      };
      await new Promise<void>((r) => host.__vibeterm_term__.write("hello 你好世界", r));
      host.__vibeterm_term__.selectAll();
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      ta.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "C",
          code: "KeyC",
          ctrlKey: true,
          shiftKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await expect(async () => {
      const copied = await page.evaluate(() => (window as MockWindow).__clipboardWrites__ ?? []);
      expect(copied.length).toBe(1);
      expect(copied[0]).toContain("hello 你好世界");
    }).toPass({ timeout: 3000 });
    await page.locator(".xterm-helper-textarea").focus();
    await page.keyboard.press("Control+c");
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("\x03");
    }).toPass({ timeout: 3000 });
  });

  test("PTY resize:聚焦对账触发尺寸断言,且 in-flight 全程串行", async ({ page }) => {
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await page.waitForTimeout(1800);
    await page.evaluate(() => {
      const w = window as MockWindow;
      w.__ptyResizes__!.length = 0;
      w.__resizeOverlaps__ = 0;
    });
    await page.evaluate(() => {
      const host = document.querySelector('[data-terminal-id="1"]')!;
      host.dispatchEvent(new Event("focusin", { bubbles: true }));
      host.dispatchEvent(new Event("focusin", { bubbles: true }));
    });
    await page.setViewportSize({ width: 900, height: 500 });
    await expect(async () => {
      const resizes = await page.evaluate(() => (window as MockWindow).__ptyResizes__!);
      expect(resizes.length).toBeGreaterThan(0);
      const [rows, cols] = await page.evaluate(() => {
        const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
          __vibeterm_term__: { rows: number; cols: number };
        };
        return [host.__vibeterm_term__.rows, host.__vibeterm_term__.cols];
      });
      expect(resizes[resizes.length - 1]).toEqual([rows, cols]);
    }).toPass({ timeout: 5000 });
    const overlaps = await page.evaluate(() => (window as MockWindow).__resizeOverlaps__!);
    expect(overlaps).toBe(0);
  });

  test("PTY resize:浮窗 attach 挂载即自动同步 PTY 尺寸(无需手动点击聚焦)", async ({ page }) => {
    await page.setViewportSize({ width: 720, height: 420 });
    await page.addInitScript(() => {
      const w = window as MockWindow;
      w.__ptyResizes__ = [];
      const internals = w.__TAURI_INTERNALS__!;
      const orig = internals.invoke;
      internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") {
          return Promise.resolve([
            {
              id: 1,
              name: "float-sync",
              cwd: "/tmp/float",
              status: "running",
              terminal_ids: [1],
              location: { kind: "Floating", label: "floating-1" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            },
          ]);
        }
        if (cmd === "spawn_terminal_in_task") {
          return Promise.resolve({ terminal_id: 1, sink_id: 42 });
        }
        if (cmd === "resize_pty") {
          w.__ptyResizes__!.push([args!.rows as number, args!.cols as number]);
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });
    await page.goto("/floating.html?taskId=1");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    await expect(async () => {
      const resizes = await page.evaluate(() => (window as MockWindow).__ptyResizes__!);
      expect(resizes.length).toBeGreaterThan(0);
      const [rows, cols] = await page.evaluate(() => {
        const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
          __vibeterm_term__: { rows: number; cols: number };
        };
        return [host.__vibeterm_term__.rows, host.__vibeterm_term__.cols];
      });
      expect(resizes[resizes.length - 1]).toEqual([rows, cols]);
    }).toPass({ timeout: 5000 });
  });

  test("任务右键菜单:Portal 到 body 且整体留在视口内", async ({ page }) => {
    await page.addInitScript(() => {
      const internals = (window as MockWindow).__TAURI_INTERNALS__!;
      const orig = internals.invoke;
      internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") {
          return Promise.resolve([
            {
              id: 1,
              name: "demo",
              cwd: null,
              status: "idle",
              terminal_ids: [],
              location: { kind: "MainWorkspace" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            },
          ]);
        }
        return orig(cmd, args);
      };
    });
    await page.setViewportSize({ width: 600, height: 220 });
    await page.goto("/");
    const row = page.locator(".task-row");
    await expect(row).toBeVisible({ timeout: 5000 });
    await row.click({ button: "right" });
    const menu = page.locator('[data-testid="task-ctx-menu"]');
    await expect(menu).toBeVisible({ timeout: 2000 });
    const escaped = await menu.evaluate(
      (el) => !el.closest('[data-testid="task-list"]') && el.parentElement?.parentElement === document.body,
    );
    expect(escaped).toBe(true);
    const box = (await menu.boundingBox())!;
    const vp = page.viewportSize()!;
    expect(box.x).toBeGreaterThanOrEqual(0);
    expect(box.y).toBeGreaterThanOrEqual(0);
    expect(box.x + box.width).toBeLessThanOrEqual(vp.width);
    expect(box.y + box.height).toBeLessThanOrEqual(vp.height);
  });

  test("任务列表:窗口高度不够时侧栏不撑破视口,列表自身可滚动", async ({ page }) => {
    await page.addInitScript(() => {
      const internals = (window as MockWindow).__TAURI_INTERNALS__!;
      const orig = internals.invoke;
      internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") {
          return Promise.resolve(
            Array.from({ length: 40 }, (_, i) => ({
              id: i + 1,
              name: `task-${i + 1}`,
              cwd: null,
              status: "idle",
              terminal_ids: [],
              location: { kind: "MainWorkspace" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            })),
          );
        }
        return orig(cmd, args);
      };
    });
    await page.setViewportSize({ width: 800, height: 300 });
    await page.goto("/");
    await expect(page.locator(".task-row").first()).toBeVisible({ timeout: 5000 });
    const list = page.locator('[data-testid="task-list"]');
    const listBox = (await list.boundingBox())!;
    expect(listBox.y + listBox.height).toBeLessThanOrEqual(300);
    const scrolled = await list.evaluate((el) => {
      const sc = el.firstElementChild?.nextElementSibling as HTMLElement;
      if (!sc || sc.scrollHeight <= sc.clientHeight) return -1;
      sc.scrollTop = 10_000;
      return sc.scrollTop;
    });
    expect(scrolled).toBeGreaterThan(0);
    await expect(page.locator(".task-row").last()).toBeInViewport();
  });

  test("壳层 HTML 不含内联 <style>(Tauri 会为其注入 CSP nonce,令 'unsafe-inline' 失效)", async ({
    page,
  }) => {
    for (const path of ["/", "/floating.html"]) {
      const html = await (await page.request.get(path)).text();
      expect(html, path).not.toMatch(/<style[\s>]/);
    }
  });

  test("WebGL 温热 LRU 池(上限 8):常规切任务保留画布零重建,超出上限驱逐最旧隐藏终端(含 loseContext)", async ({
    page,
  }) => {
    await page.addInitScript(() => {
      const w = window as MockWindow;
      w.__webglLoseContextCalls__ = 0;
      const proto = WebGL2RenderingContext?.prototype;
      if (proto && typeof proto.getExtension === "function") {
        const origGetExt = proto.getExtension;
        proto.getExtension = function (name: string) {
          const ext = origGetExt.call(this, name);
          if (name === "WEBGL_lose_context" && ext && typeof ext.loseContext === "function") {
            const origLose = ext.loseContext.bind(ext);
            return new Proxy(ext, {
              get(target, prop, receiver) {
                if (prop === "loseContext") {
                  return () => {
                    w.__webglLoseContextCalls__ = (w.__webglLoseContextCalls__ ?? 0) + 1;
                    return origLose();
                  };
                }
                const v = Reflect.get(target, prop, receiver);
                return typeof v === "function" ? v.bind(target) : v;
              },
            });
          }
          return ext;
        };
      }
      let nextTerm = 1;
      const internals = w.__TAURI_INTERNALS__!;
      const orig = internals.invoke;
      internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") {
          return Promise.resolve(
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10].map((id) => ({
              id,
              name: `task-${id}`,
              cwd: null,
              status: "idle",
              terminal_ids: [],
              location: { kind: "MainWorkspace" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            })),
          );
        }
        if (cmd === "spawn_terminal_in_task") {
          return Promise.resolve({ terminal_id: nextTerm++, sink_id: null });
        }
        return orig(cmd, args);
      };
    });
    await page.goto("/");
    const paneStates = () =>
      page.evaluate(() =>
        [...document.querySelectorAll<HTMLElement>("[data-testid^='task-pane-']")].map((pane) => ({
          id: pane.getAttribute("data-testid"),
          active: pane.getAttribute("data-task-active") === "true",
          cssVisible: getComputedStyle(pane).visibility === "visible",
          canvases: pane.querySelectorAll("canvas").length,
        })),
      );
    await expect(page.locator('[data-testid="task-pane-1"] [data-terminal-id]')).toBeVisible({
      timeout: 15000,
    });
    // 1) 切到 task-3 再切回 task-1:两者均留在 8 槽温热池内,不触发 loseContext 冷销毁
    await page.locator('[data-testid="task-item-3"]').click();
    await expect(page.locator('[data-testid="task-pane-3"] [data-terminal-id]')).toBeVisible({
      timeout: 10000,
    });
    await expect(page.locator('[data-testid="task-pane-1"]')).toBeHidden();
    const after3 = await paneStates();
    expect(after3.find((p) => p.id === "task-pane-1")?.canvases).toBeGreaterThan(0);
    expect(after3.find((p) => p.id === "task-pane-3")?.canvases).toBeGreaterThan(0);
    expect(
      await page.evaluate(() => (window as MockWindow).__webglLoseContextCalls__ ?? 0),
    ).toBe(0);

    // 2) 依次访问超过 8 个任务(task-4..task-10):活跃画布总数受限于 <= 8,且最旧隐藏上下文经 loseContext 干净释放
    for (const id of [4, 5, 6, 7, 8, 9, 10]) {
      await page.locator(`[data-testid="task-item-${id}"]`).click();
      await expect(page.locator(`[data-testid="task-pane-${id}"] [data-terminal-id]`)).toBeVisible(
        { timeout: 10000 },
      );
    }
    const after10 = await paneStates();
    const warmCount = after10.filter((p) => p.canvases > 0).length;
    expect(warmCount).toBeLessThanOrEqual(8);
    expect(after10.find((p) => p.id === "task-pane-10")?.canvases).toBeGreaterThan(0);
    const loseCalls = await page.evaluate(
      () => (window as MockWindow).__webglLoseContextCalls__ ?? 0,
    );
    expect(loseCalls).toBeGreaterThanOrEqual(1);
  });

  test("NewTaskDialog 与模态框复制:编辑框复制写剪贴板且不向后台终端泄漏", async ({ page }) => {
    await installTerminalWithPtyCapture(page, { taskName: "bg-term" });
    await installClipboardMock(page);
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });
    // 在后台终端制造选区,确认模态框里的 edit_copy 优先复制输入框而非后台终端
    await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void; selectAll: () => void };
      };
      await new Promise<void>((r) => host.__vibeterm_term__.write("terminal-only-text", r));
      host.__vibeterm_term__.selectAll();
    });

    await page.locator('[data-testid="task-create-btn"]').click();
    const dialog = page.locator('[data-testid="new-task-dialog"]');
    await expect(dialog).toBeVisible({ timeout: 3000 });

    const nameInput = page.locator('[data-testid="new-task-name"]');
    await nameInput.fill("modal-task-name");
    await nameInput.focus();
    await nameInput.evaluate((el) => {
      const inp = el as HTMLInputElement;
      inp.setSelectionRange(0, inp.value.length);
    });

    // 触发窗口级 edit_copy(等同 macOS 菜单 Cmd+C),应复制到模态输入框选区
    await page.evaluate(() => {
      (window as MockWindow).__emitTauriEvent__?.("window_action", "edit_copy");
    });
    await expect(async () => {
      const copied = await page.evaluate(() => (window as MockWindow).__clipboardWrites__ ?? []);
      expect(copied).toEqual(["modal-task-name"]);
    }).toPass({ timeout: 3000 });

    // 在模态输入框内按 Ctrl+C 不得把 SIGINT 泄漏到后台 PTY
    await page.keyboard.press("Control+c");
    await page.waitForTimeout(150);
    expect(await decodedPtyWrites(page)).toBe("");

    await page.keyboard.press("Escape");
    await expect(dialog).toBeHidden({ timeout: 2000 });
  });

  test("DiffViewer 与 PromptPicker 面板:挂载、渲染与关闭无报错", async ({ page }) => {
    await installTerminalWithPtyCapture(page, { taskName: "repo-task", cwd: "/tmp/demo-repo" });
    await page.addInitScript(() => {
      const internals = (window as MockWindow).__TAURI_INTERNALS__!;
      const orig = internals.invoke;
      internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "git_diff") {
          return Promise.resolve({
            source: String(args?.source ?? "unstaged"),
            base: "main",
            raw: "diff --git a/src/demo.rs b/src/demo.rs\n--- a/src/demo.rs\n+++ b/src/demo.rs\n@@ -1 +1 @@\n-old\n+new\n",
            truncated: false,
          });
        }
        if (cmd === "get_prompts") {
          return Promise.resolve({
            schema_version: 1,
            prompts: [
              {
                id: "demo-prompt",
                name: "Demo Shell Prompt",
                content: "echo hello",
                kind: "terminal",
                shortcut: null,
              },
            ],
          });
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });

    // 1. 通过命令面板打开 DiffViewer
    const paletteInput = page.locator('[data-testid="palette-input"]');
    await expect(async () => {
      await page.keyboard.press("Control+k");
      await expect(paletteInput).toBeVisible({ timeout: 300 });
    }).toPass({ timeout: 5000 });
    await page.locator('[data-testid="palette-item-cmd:open-diff"]').click();
    await expect(page.locator('[data-testid="diff-tab-unstaged"]')).toBeVisible({ timeout: 3000 });
    await expect(page.locator('[data-testid="diff-tab-staged"]')).toBeVisible();
    await expect(page.locator('[data-testid="diff-tab-base"]')).toBeVisible();
    await expect(page.getByText("src/demo.rs", { exact: true })).toBeVisible({ timeout: 3000 });
    await page.locator('[data-testid="diff-close"]').click();
    await expect(page.locator('[data-testid="diff-tab-unstaged"]')).toBeHidden({ timeout: 2000 });

    // 2. 双击 Control 打开 PromptPicker(DoubleTap+Mod)
    const picker = page.locator('[data-testid="prompt-picker"]');
    await expect(async () => {
      await page.keyboard.press("Control");
      await page.keyboard.press("Control");
      await expect(picker).toBeVisible({ timeout: 400 });
    }).toPass({ timeout: 5000 });
    await expect(page.locator('[data-testid="prompt-picker-input"]')).toBeVisible();
    await expect(picker).toContainText("Demo Shell Prompt");
    await page.keyboard.press("Escape");
    await expect(picker).toBeHidden({ timeout: 2000 });
  });
});

test.describe("macOS UA 快捷键与剪贴板", () => {
  test.use({ userAgent: MAC_UA });

  test.beforeEach(async ({ page }) => {
    attachErrorCollectors(page);
    await installTauriMock(page);
  });

  test.afterEach(async ({ page }) => {
    expect(pageErrors.get(page) ?? [], "unexpected pageerror or console.error").toEqual([]);
  });

  test("macOS UA:Meta+K 命令面板、Meta+C 复制选区、Meta+V 粘贴且 Control+V 不触发粘贴", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page);
    await installClipboardMock(page, "mac-pasted-text");
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });

    // 1. Meta+K 打开命令面板,Esc 关闭
    const paletteInput = page.locator('[data-testid="palette-input"]');
    await expect(async () => {
      await page.keyboard.press("Meta+k");
      await expect(paletteInput).toBeVisible({ timeout: 300 });
    }).toPass({ timeout: 5000 });
    await page.keyboard.press("Escape");
    await expect(paletteInput).toBeHidden({ timeout: 2000 });

    // 2. Meta+C 复制终端选区
    await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void; selectAll: () => void };
      };
      await new Promise<void>((r) => host.__vibeterm_term__.write("macos 选区文本", r));
      host.__vibeterm_term__.selectAll();
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      ta.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "c",
          code: "KeyC",
          metaKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await expect(async () => {
      const copied = await page.evaluate(() => (window as MockWindow).__clipboardWrites__ ?? []);
      expect(copied.length).toBe(1);
      expect(copied[0]).toContain("macos 选区文本");
    }).toPass({ timeout: 3000 });

    // 3. Meta+V 走 paste_clipboard 写入 PTY,Control+V 不触发 paste_clipboard
    await page.evaluate(() => {
      (window as MockWindow).__ptyWrites__!.length = 0;
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      ta.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "v",
          code: "KeyV",
          metaKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("mac-pasted-text");
    }).toPass({ timeout: 3000 });
    const callsAfterMetaV = await page.evaluate(() => (window as MockWindow).__pasteCalls__ ?? 0);
    expect(callsAfterMetaV).toBe(1);

    // Control+V 在 macOS 下不是粘贴快捷键,不应再次调用 paste_clipboard
    await page.evaluate(() => {
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      ta.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "v",
          code: "KeyV",
          ctrlKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await page.waitForTimeout(200);
    const callsAfterCtrlV = await page.evaluate(() => (window as MockWindow).__pasteCalls__ ?? 0);
    expect(callsAfterCtrlV).toBe(1);
  });
});

test.describe("Windows UA 兼容与回归", () => {
  test.use({ userAgent: WIN_UA });

  test.beforeEach(async ({ page }) => {
    attachErrorCollectors(page);
    await installTauriMock(page);
  });

  test.afterEach(async ({ page }) => {
    expect(pageErrors.get(page) ?? [], "unexpected pageerror or console.error").toEqual([]);
  });

  test("Windows AltGr 不误触 close_split / Mod+<sym> / 任务切换,非终端区拦截 WebView2 浏览器热键", async ({
    page,
  }) => {
    await page.addInitScript(() => {
      let nextTerm = 1;
      const w = window as MockWindow;
      w.__ptyWrites__ = [];
      const internals = w.__TAURI_INTERNALS__!;
      const orig = internals.invoke;
      internals.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") {
          return Promise.resolve([
            {
              id: 1,
              name: "win-task-1",
              cwd: null,
              status: "idle",
              terminal_ids: [],
              location: { kind: "MainWorkspace" },
              split_tree: {
                kind: "split",
                orientation: "h",
                ratios: [0.5, 0.5],
                children: [
                  { kind: "leaf", slot_id: 0 },
                  { kind: "leaf", slot_id: 1 },
                ],
              },
              notify_muted: false,
            },
            {
              id: 2,
              name: "win-task-2",
              cwd: null,
              status: "idle",
              terminal_ids: [],
              location: { kind: "MainWorkspace" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            },
          ]);
        }
        if (cmd === "get_keybindings" || cmd === "get_default_keybindings") {
          return Promise.resolve({
            schema_version: 1,
            bindings: [
              { command: "command_palette", keys: "Ctrl+Shift+P", when: null },
              { command: "new_task", keys: "Ctrl+Shift+N", when: null },
              { command: "close_split", keys: "Ctrl+Alt+W", when: null },
              { command: "prev_task", keys: "Mod+[", when: null },
              { command: "next_task", keys: "Mod+]", when: null },
              { command: "open_settings", keys: "Mod+,", when: null },
            ],
          });
        }
        if (cmd === "spawn_terminal_in_task") {
          return Promise.resolve({ terminal_id: nextTerm++, sink_id: null });
        }
        if (cmd === "write_pty") {
          w.__ptyWrites__!.push(args!.data as number[]);
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    await page.locator('[data-testid="split-slot-1-0"] [data-terminal-id]').waitFor({
      state: "attached",
      timeout: 10_000,
    });
    await page.locator('[data-testid="split-slot-1-1"] [data-terminal-id]').waitFor({
      state: "attached",
      timeout: 10_000,
    });
    await expect(page.locator('[data-testid="task-pane-1"]')).toHaveAttribute(
      "data-task-active",
      "true",
    );

    // 1. AltGr 组合键(ctrlKey + altKey + getModifierState("AltGraph")=true)不得触发任何快捷键
    const altGrResults = await page.evaluate(() => {
      const ta = document.querySelector(
        '[data-testid="split-slot-1-0"] .xterm-helper-textarea',
      ) as HTMLTextAreaElement;
      ta.focus();
      const fireAltGr = (key: string, code: string) => {
        const ev = new KeyboardEvent("keydown", {
          key,
          code,
          ctrlKey: true,
          altKey: true,
          bubbles: true,
          cancelable: true,
        });
        Object.defineProperty(ev, "getModifierState", {
          value: (m: string) => m === "AltGraph" || m === "Control" || m === "Alt",
        });
        ta.dispatchEvent(ev);
        return ev.defaultPrevented;
      };
      return {
        closeSplitPrevented: fireAltGr("w", "KeyW"),
        modBracketPrevented: fireAltGr("[", "Digit8"),
        taskSwitchPrevented: fireAltGr("2", "Digit2"),
      };
    });
    expect(altGrResults.closeSplitPrevented).toBe(false);
    expect(altGrResults.modBracketPrevented).toBe(false);
    expect(altGrResults.taskSwitchPrevented).toBe(false);
    // 分屏数保持 2 且仍在任务 1
    await expect(page.locator('[data-testid="split-slot-1-0"]')).toBeVisible();
    await expect(page.locator('[data-testid="split-slot-1-1"]')).toBeVisible();
    await expect(page.locator('[data-testid="task-pane-1"]')).toHaveAttribute(
      "data-task-active",
      "true",
    );

    // 2. 非终端区按下 WebView2 浏览器热键(F5 / Ctrl+P / Ctrl+R / Alt+ArrowLeft)应被 preventDefault
    const browserBlocked = await page.evaluate(() => {
      const sidebar = document.querySelector('[data-testid="task-list"]') as HTMLElement;
      const fire = (init: KeyboardEventInit) => {
        const ev = new KeyboardEvent("keydown", { ...init, bubbles: true, cancelable: true });
        sidebar.dispatchEvent(ev);
        return ev.defaultPrevented;
      };
      return {
        f5: fire({ key: "F5", code: "F5" }),
        ctrlP: fire({ key: "p", code: "KeyP", ctrlKey: true }),
        ctrlR: fire({ key: "r", code: "KeyR", ctrlKey: true }),
        altLeft: fire({ key: "ArrowLeft", code: "ArrowLeft", altKey: true }),
      };
    });
    expect(browserBlocked).toEqual({ f5: true, ctrlP: true, ctrlR: true, altLeft: true });

    // 3. 终端内 Ctrl+R 仍放行到达 PTY(\x12),且真正 Ctrl+Alt+2(无 AltGraph)正常切换任务
    await page.evaluate(() => {
      (window as MockWindow).__ptyWrites__!.length = 0;
    });
    await page.locator('[data-testid="split-slot-1-0"] .xterm-helper-textarea').focus();
    await page.keyboard.press("Control+r");
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("\x12");
    }).toPass({ timeout: 3000 });

    await page.evaluate(() => {
      window.dispatchEvent(
        new KeyboardEvent("keydown", {
          key: "2",
          code: "Digit2",
          ctrlKey: true,
          altKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
    });
    await expect(page.locator('[data-testid="task-pane-2"]')).toHaveAttribute(
      "data-task-active",
      "true",
      { timeout: 3000 },
    );
  });

  test("Windows Ctrl+Shift+C 空选区仍 preventDefault 且不泄漏 keyup;FILE_PATH_REGEX 匹配盘符路径并拒绝 UNC", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page, { taskName: "win-paths" });
    await installClipboardMock(page);
    await page.addInitScript(() => {
      const w = window as MockWindow;
      w.__openExternalCalls__ = [];
      const orig = w.__TAURI_INTERNALS__!.invoke;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "open_external") {
          w.__openExternalCalls__!.push(String(args?.target ?? ""));
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });

    // 1. 空选区按 Ctrl+Shift+C:preventDefault=true,不写剪贴板,且开启 win32InputMode 后不发孤儿 keyup
    const emptyCopyPrevented = await page.evaluate(async () => {
      const w = window as MockWindow;
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: {
          write: (s: string, cb?: () => void) => void;
          clearSelection: () => void;
        };
      };
      await new Promise<void>((r) => host.__vibeterm_term__.write("\x1b[?9001h", r));
      w.__ptyWrites__!.length = 0;
      host.__vibeterm_term__.clearSelection();
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      const kd = new KeyboardEvent("keydown", {
        key: "C",
        code: "KeyC",
        ctrlKey: true,
        shiftKey: true,
        bubbles: true,
        cancelable: true,
      });
      ta.dispatchEvent(kd);
      ta.dispatchEvent(
        new KeyboardEvent("keyup", {
          key: "C",
          code: "KeyC",
          ctrlKey: true,
          shiftKey: true,
          bubbles: true,
          cancelable: true,
        }),
      );
      return kd.defaultPrevented;
    });
    expect(emptyCopyPrevented).toBe(true);
    await page.waitForTimeout(150);
    expect(await page.evaluate(() => (window as MockWindow).__clipboardWrites__ ?? [])).toEqual([]);
    expect(await decodedPtyWrites(page)).toBe("");

    // 2. FILE_PATH_REGEX 识别 Windows 盘符路径并拒绝 UNC (\\server\share\foo)
    const linkResult = await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: {
          reset: () => void;
          write: (s: string, cb?: () => void) => void;
          _core: {
            _linkProviderService: {
              linkProviders: Array<{
                provideLinks: (
                  y: number,
                  cb: (
                    links:
                      | Array<{ text: string; activate: (e: MouseEvent, text: string) => void }>
                      | undefined,
                  ) => void,
                ) => void;
              }>;
            };
          };
        };
      };
      const term = host.__vibeterm_term__;
      term.reset();
      await new Promise<void>((r) =>
        term.write(
          "err C:\\Users\\alice\\proj\\src\\main.rs:42:10 unc \\\\server\\share\\foo (/Users/mt/dev/TeraHi... · [/Users/mt/dev/TeraHi…] saved /tmp/report.txt.\r\n",
          r,
        ),
      );
      const found: Array<{ text: string; activate: (e: MouseEvent, text: string) => void }> = [];
      for (const provider of term._core._linkProviderService.linkProviders) {
        const res = await new Promise<
          Array<{ text: string; activate: (e: MouseEvent, text: string) => void }> | undefined
        >((resolve) => provider.provideLinks(1, resolve));
        if (res) found.push(...res);
      }
      for (const expected of [
        "C:\\Users\\alice\\proj\\src\\main.rs:42:10",
        "/Users/mt/dev/TeraHi...",
        "/Users/mt/dev/TeraHi…",
        "/tmp/report.txt",
      ]) {
        const hit = found.find((l) => l.text === expected);
        if (hit) hit.activate(new MouseEvent("click", { ctrlKey: true }), hit.text);
      }
      // OSC 8 linkHandler:本机 file:// 超链接在按住 Ctrl/Cmd 点击时转发给 open_external
      const osc8Term = term as unknown as {
        options?: { linkHandler?: { activate?: (e: MouseEvent, uri: string) => void } };
      };
      osc8Term.options?.linkHandler?.activate?.(
        new MouseEvent("click", { ctrlKey: true }),
        "file:///Users/mt/dev/TeraHive/README.md#L12",
      );
      return found.map((l) => l.text);
    });
    expect(linkResult).toContain("C:\\Users\\alice\\proj\\src\\main.rs:42:10");
    expect(linkResult).toContain("/Users/mt/dev/TeraHi...");
    expect(linkResult).toContain("/Users/mt/dev/TeraHi…");
    expect(linkResult).toContain("/tmp/report.txt");
    expect(linkResult.some((t) => t.includes("server") || t.includes("share"))).toBe(false);
    await expect(async () => {
      const opened = await page.evaluate(() => (window as MockWindow).__openExternalCalls__ ?? []);
      expect(opened).toEqual([
        "C:\\Users\\alice\\proj\\src\\main.rs",
        "/Users/mt/dev/TeraHi...",
        "/Users/mt/dev/TeraHi…",
        "/tmp/report.txt",
        "file:///Users/mt/dev/TeraHive/README.md#L12",
      ]);
    }).toPass({ timeout: 3000 });
  });

  test("Windows UA:展示 Ctrl+Shift+... 提示与格式化键位、0px 窗口圆角、隐藏 Dock 角标选项", async ({
    page,
  }) => {
    await page.addInitScript(() => {
      const w = window as MockWindow;
      w.__openConfigDirCalls__ = 0;
      const orig = w.__TAURI_INTERNALS__!.invoke;
      const winBindings = {
        schema_version: 1,
        bindings: [
          { command: "command_palette", keys: "Ctrl+Shift+P", when: null },
          { command: "new_task", keys: "Ctrl+Shift+N", when: null },
          { command: "close_terminal", keys: "Ctrl+Shift+W", when: null },
          { command: "split_horizontal", keys: "Ctrl+Shift+D", when: null },
          { command: "split_vertical", keys: "Ctrl+Alt+D", when: null },
          { command: "font_size_up", keys: "Mod+=", when: null },
          { command: "open_settings", keys: "Mod+,", when: null },
          { command: "prompt_picker", keys: "DoubleTap+Mod", when: null },
        ],
      };
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "get_keybindings" || cmd === "get_default_keybindings") {
          return Promise.resolve(winBindings);
        }
        if (cmd === "open_config_dir") {
          w.__openConfigDirCalls__ = (w.__openConfigDirCalls__ ?? 0) + 1;
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    const emptyHint = page.locator('[data-testid="empty-hint"]');
    await expect(emptyHint).toBeVisible({ timeout: 5000 });

    // 1. data-platform="other" 与 0px 窗口圆角
    const platformAndRadius = await page.evaluate(() => ({
      platform: document.documentElement.dataset.platform,
      bodyRadius: getComputedStyle(document.body).borderTopLeftRadius,
    }));
    expect(platformAndRadius).toEqual({ platform: "other", bodyRadius: "0px" });

    // 2. 空态提示与按钮 tooltip 使用 Windows 快捷键(不含 Cmd+N)
    await expect(emptyHint).toContainText("Ctrl+Shift+N");
    await expect(emptyHint).toContainText("Ctrl+Shift+P");
    await expect(emptyHint).toContainText("Ctrl+,");
    await expect(emptyHint).not.toContainText("Cmd+N");
    await expect(page.locator('[data-testid="task-create-btn"]')).toHaveAttribute(
      "title",
      /Ctrl\+Shift\+N/,
    );
    await expect(page.locator('[data-testid="settings-btn"]')).toHaveAttribute("title", /Ctrl\+,/);

    // 3. 命令面板包含「打开配置目录」并调 open_config_dir IPC
    const paletteInput = page.locator('[data-testid="palette-input"]');
    await expect(async () => {
      await page.keyboard.press("Control+Shift+P");
      await expect(paletteInput).toBeVisible({ timeout: 300 });
    }).toPass({ timeout: 5000 });
    await page.locator('[data-testid="palette-item-cmd:open-config-dir"]').click();
    await expect(async () => {
      expect(await page.evaluate(() => (window as MockWindow).__openConfigDirCalls__ ?? 0)).toBe(1);
    }).toPass({ timeout: 3000 });

    // 4. 设置 → 快捷键页格式化显示 Ctrl+= / DoubleTap+Ctrl(不显示原始 Mod)
    await page.locator('[data-testid="settings-btn"]').click();
    await expect(page.locator('[data-testid="settings-panel"]')).toBeVisible({ timeout: 3000 });
    await page.locator('[data-testid="settings-tab-keys"]').click();
    const fontUpRow = page.locator('[data-testid="keys-row-font_size_up"]');
    await expect(fontUpRow).toContainText("Ctrl+=");
    await expect(fontUpRow).not.toContainText("Mod+=");
    const promptRow = page.locator('[data-testid="keys-row-prompt_picker"]');
    await expect(promptRow).toContainText("DoubleTap+Ctrl");
    await expect(promptRow).not.toContainText("DoubleTap+Mod");

    // 5. 设置 → 通知页在 Windows 隐藏 macOS 专属 dock_badge_unseen 开关
    await page.locator('[data-testid="settings-tab-notify"]').click();
    await expect(page.locator('[data-testid="notify-focused-other-toggle"]')).toBeVisible({
      timeout: 3000,
    });
    await expect(page.locator('[data-testid="notify-focused-other-toggle"]')).toHaveAttribute(
      "aria-checked",
      "false",
    );
    await expect(page.locator('[data-testid="notify-dock-badge-toggle"]')).toHaveCount(0);
  });

  test("单击输入行移光标(中文宽字符字素级精准步数 + 历史区忽略)与自然按词编辑键位", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page, { taskName: "click-cursor" });
    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });

    // 写入 1 行历史 + 1 行带 OSC 133;B 的中文输入行(5 个汉字 = 10 cell,但应只发 3 次 ESC[D 移到第 3 个汉字前)
    await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { reset: () => void; write: (s: string, cb?: () => void) => void };
      };
      const term = host.__vibeterm_term__;
      term.reset();
      await new Promise<void>((r) =>
        term.write("history line output\r\n\x1b]133;A\x07> \x1b]133;B\x07你好世界呀", r),
      );
    });

    // 1. 点击第 0 行(历史输出行):不得发出任何方向键
    await page.evaluate(() => {
      const screen = document.querySelector(".xterm-screen") as HTMLElement;
      const rect = screen.getBoundingClientRect();
      const x = rect.left + 30;
      const y = rect.top + 4;
      screen.dispatchEvent(
        new MouseEvent("mousedown", { button: 0, clientX: x, clientY: y, bubbles: true }),
      );
      screen.dispatchEvent(
        new MouseEvent("mouseup", { button: 0, detail: 1, clientX: x, clientY: y, bubbles: true }),
      );
    });
    await page.waitForTimeout(80);
    expect(await decodedPtyWrites(page)).toBe("");

    // 2. 点击第 1 行(当前输入行 `> 你好世界呀` 中 `世` 所在的第 6 列: `> `[2] + `你好`[4] = col 6):
    // 当前光标在末尾(`> `[2] + 5 个汉字[10] = col 12),距离 `世` 共 3 个汉字(`世界呀`) → 应只发 3 个 `\x1b[D`(而非 6 个!)
    await page.evaluate(() => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { cols: number; rows: number };
      };
      const term = host.__vibeterm_term__;
      const screen = document.querySelector(".xterm-screen") as HTMLElement;
      const rect = screen.getBoundingClientRect();
      const cellW = rect.width / term.cols;
      const cellH = rect.height / term.rows;
      const x = rect.left + cellW * 6.3;
      const y = rect.top + cellH * 1.4;
      screen.dispatchEvent(
        new MouseEvent("mousedown", { button: 0, clientX: x, clientY: y, bubbles: true }),
      );
      screen.dispatchEvent(
        new MouseEvent("mouseup", { button: 0, detail: 1, clientX: x, clientY: y, bubbles: true }),
      );
    });
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toBe("\x1b[D\x1b[D\x1b[D");
    }).toPass({ timeout: 3000 });

    // 3. 自然按词移动/删词键位:Alt+ArrowLeft → \x1bb, Alt+Backspace → \x1b\x7f
    await page.evaluate(() => {
      (window as MockWindow).__ptyWrites__!.length = 0;
    });
    await page.locator(".xterm-helper-textarea").focus();
    await page.keyboard.press("Alt+ArrowLeft");
    await page.keyboard.press("Alt+Backspace");
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toBe("\x1bb\x1b\x7f");
    }).toPass({ timeout: 3000 });
  });

  test("OSC 133 右键复制命令输出、QuickSelect 角标提取与结合实时 CWD 的相对路径点击", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page, { taskName: "osc133-quick" });
    await installClipboardMock(page);
    await page.addInitScript(() => {
      const w = window as MockWindow;
      const extCalls: Array<{ target: string; cwd: unknown }> = [];
      (w as unknown as { __extFullCalls__: typeof extCalls }).__extFullCalls__ = extCalls;
      const orig = w.__TAURI_INTERNALS__!.invoke;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "get_terminal_cwd") {
          return Promise.resolve("/Users/mt/dev/VibeTerm");
        }
        if (cmd === "open_external") {
          extCalls.push({ target: String(args?.target ?? ""), cwd: args?.cwd ?? null });
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });

    await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { reset: () => void; write: (s: string, cb?: () => void) => void };
      };
      const term = host.__vibeterm_term__;
      term.reset();
      await new Promise<void>((r) =>
        term.write(
          "\x1b]133;A\x07$ cargo test\x1b]133;B\x07\r\n\x1b]133;C\x07FAIL src/main.rs:88:4 commit d3ec65a\r\n\x1b]133;D;1\x07\x1b]133;A\x07$ \x1b]133;B\x07",
          r,
        ),
      );
    });

    // 1. 右键菜单「复制该条命令输出」只复制纯净命令输出行
    const host = page.locator('[data-terminal-id="1"]');
    await host.click({ button: "right", position: { x: 40, y: 24 } });
    await page.locator('[data-testid="ctxmenu-copy-cmd-output"]').click();
    await expect(async () => {
      const clips = await page.evaluate(() => (window as MockWindow).__clipboardWrites__ ?? []);
      expect(clips).toEqual(["FAIL src/main.rs:88:4 commit d3ec65a"]);
    }).toPass({ timeout: 3000 });

    // 2. QuickSelect 浮层:打开后能识别路径与 commit hash,点击角标复制到剪贴板
    await host.click({ button: "right", position: { x: 40, y: 24 } });
    await page.locator('[data-testid="ctxmenu-quick-select"]').click();
    await expect(page.locator('[data-testid="terminal-quick-select"]')).toBeVisible({
      timeout: 3000,
    });
    await page.locator('[data-testid="quick-select-hint-a"]').click();
    await expect(page.locator('[data-testid="terminal-quick-select"]')).toHaveCount(0);
    await expect(async () => {
      const clips = await page.evaluate(() => (window as MockWindow).__clipboardWrites__ ?? []);
      expect(clips[clips.length - 1]).toBe("src/main.rs:88:4");
    }).toPass({ timeout: 3000 });

    // 3. 相对路径 `src/main.rs:88:4` Ctrl+Click 自动附带终端实时 CWD 调用 open_external
    await page.evaluate(async () => {
      const h = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: {
          _core: {
            _linkProviderService: {
              linkProviders: Array<{
                provideLinks: (
                  y: number,
                  cb: (
                    links:
                      | Array<{ text: string; activate: (e: MouseEvent, text: string) => void }>
                      | undefined,
                  ) => void,
                ) => void;
              }>;
            };
          };
        };
      };
      const found: Array<{ text: string; activate: (e: MouseEvent, text: string) => void }> = [];
      for (const p of h.__vibeterm_term__._core._linkProviderService.linkProviders) {
        const res = await new Promise<
          Array<{ text: string; activate: (e: MouseEvent, text: string) => void }> | undefined
        >((resolve) => p.provideLinks(2, resolve));
        if (res) found.push(...res);
      }
      const relHit = found.find((l) => l.text === "src/main.rs:88:4");
      relHit?.activate(new MouseEvent("click", { ctrlKey: true }), relHit.text);
    });
    await expect(async () => {
      const calls = await page.evaluate(
        () =>
          (window as unknown as { __extFullCalls__: Array<{ target: string; cwd: unknown }> })
            .__extFullCalls__,
      );
      expect(calls).toEqual([{ target: "src/main.rs", cwd: "/Users/mt/dev/VibeTerm" }]);
    }).toPass({ timeout: 3000 });
  });

  test("分屏增强(新分屏继承实时 CWD + 单分屏临时放大)及设置快捷键总览与小技巧页", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page, { taskName: "splits-tips" });
    await page.addInitScript(() => {
      const w = window as MockWindow;
      const spawnedCwds: Array<string | null> = [];
      (w as unknown as { __spawnedCwds__: typeof spawnedCwds }).__spawnedCwds__ = spawnedCwds;
      let nextTid = 1;
      const orig = w.__TAURI_INTERNALS__!.invoke;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "get_terminal_cwd") {
          return Promise.resolve("/Users/mt/dev/VibeTerm/web");
        }
        if (cmd === "spawn_terminal_in_task") {
          const opts = (args?.opts ?? {}) as { cwd?: string | null };
          spawnedCwds.push(opts.cwd ?? null);
          return Promise.resolve({ terminal_id: nextTid++, sink_id: null });
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });

    // 1. 点击水平分屏:新分屏自动继承当前焦点终端的实时子目录 `/Users/mt/dev/VibeTerm/web`
    await page.locator('[data-testid="split-h-btn"]').click();
    await page.locator('[data-terminal-id="2"]').waitFor({ state: "attached", timeout: 10_000 });
    const spawnedCwds = await page.evaluate(
      () => (window as unknown as { __spawnedCwds__: Array<string | null> }).__spawnedCwds__,
    );
    expect(spawnedCwds).toEqual([null, "/Users/mt/dev/VibeTerm/web"]);

    // 2. 多分屏时出现「临时放大」按钮,点击将当前分屏铺满,再次点击还原
    const zoomBtn = page.locator('[data-testid="split-zoom-btn"]');
    await expect(zoomBtn).toBeVisible({ timeout: 3000 });
    await zoomBtn.click();
    await expect(page.locator('[data-zoomed="true"]')).toHaveCount(1);
    await zoomBtn.click();
    await expect(page.locator('[data-zoomed="true"]')).toHaveCount(0);

    // 3. 顶部 `?` 按钮一键打开「使用小技巧」页(含跨任务 AI 联调卡片),并可跳往终端设置切换跨任务桥接开关及查看全部快捷键
    await page.addInitScript(() => {});
    const bridgeCalls: boolean[] = [];
    await page.evaluate(() => {
      const w = window as MockWindow;
      const calls: boolean[] = [];
      (w as unknown as { __bridgeCalls__: boolean[] }).__bridgeCalls__ = calls;
      const prev = w.__TAURI_INTERNALS__!.invoke;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "set_agent_bridge") {
          calls.push(Boolean(args?.enabled));
          return Promise.resolve(null);
        }
        return prev(cmd, args);
      };
    });
    void bridgeCalls;

    await page.locator('[data-testid="tips-btn"]').click();
    await expect(page.locator('[data-testid="settings-tips-view"]')).toBeVisible({
      timeout: 3000,
    });
    await expect(page.locator('[data-testid="tip-card-click_cursor"]')).toBeVisible();
    await expect(page.locator('[data-testid="tip-card-agent_bridge"]')).toBeVisible();

    await page.locator('[data-testid="settings-tab-terminal"]').click();
    const bridgeCheckbox = page.locator('[data-testid="toggle-agent-bridge"]');
    await expect(bridgeCheckbox).toBeVisible();
    await expect(bridgeCheckbox).toBeChecked();
    await bridgeCheckbox.uncheck();
    await bridgeCheckbox.check();
    const recordedBridgeCalls = await page.evaluate(
      () => (window as unknown as { __bridgeCalls__: boolean[] }).__bridgeCalls__,
    );
    expect(recordedBridgeCalls).toEqual([false, true]);

    await page.locator('[data-testid="settings-tab-keys"]').click();
    await expect(page.locator('[data-testid="keys-builtin-section"]')).toBeVisible();
    await expect(page.locator('[data-testid="keys-builtin-click_cursor"]')).toBeVisible();
    await page.locator('[data-testid="keys-search-input"]').fill("QuickSelect");
    await expect(page.locator('[data-testid="keys-row-quick_select"]')).toBeVisible();
    await expect(page.locator('[data-testid="keys-row-new_task"]')).toHaveCount(0);
  });

  test("文件夹拖入任务列表自动弹出预填新建任务框,且设置支持切换新建任务插入顶部/尾部", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page, { taskName: "existing-task" });
    await page.addInitScript(() => {
      const w = window as MockWindow;
      const posCalls: string[] = [];
      (w as unknown as { __posCalls__: string[] }).__posCalls__ = posCalls;
      const orig = w.__TAURI_INTERNALS__!.invoke;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "resolve_dropped_folder") {
          const paths = (args?.paths as string[] | undefined) ?? [];
          const first = paths[0] ?? "";
          if (first.endsWith(".png")) return Promise.resolve(null);
          const name = first.replace(/[/\\]+$/, "").split(/[/\\]/).pop() ?? "folder";
          return Promise.resolve({ name, path: first });
        }
        if (cmd === "set_new_task_position") {
          posCalls.push(String(args?.position ?? ""));
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    const sidebar = page.locator('[data-testid="task-sidebar"]');
    await expect(sidebar).toBeVisible();
    const box = await sidebar.boundingBox();
    expect(box).not.toBeNull();
    const dpr = await page.evaluate(() => window.devicePixelRatio || 1);
    const dropPos = {
      x: Math.round((box!.x + box!.width / 2) * dpr),
      y: Math.round((box!.y + 80) * dpr),
    };

    // 1) 拖入普通文件(.png)到任务列表 → 忽略,不弹新建任务框
    await page.evaluate((position) => {
      const w = window as MockWindow;
      w.__emitTauriEvent__?.("tauri://drag-drop", {
        paths: ["C:\\Users\\demo\\screenshot.png"],
        position,
      });
    }, dropPos);
    await expect(page.locator('[data-testid="new-task-dialog"]')).toHaveCount(0);

    // 2) 拖悬停高亮 + 放下真实文件夹 → 自动弹出新建任务框,自动填好文件夹名与路径
    await page.evaluate((position) => {
      const w = window as MockWindow;
      w.__emitTauriEvent__?.("tauri://drag-over", { position });
    }, dropPos);
    await expect(sidebar).toHaveAttribute("data-drop-active", "true");

    await page.evaluate((position) => {
      const w = window as MockWindow;
      w.__emitTauriEvent__?.("tauri://drag-drop", {
        paths: ["C:\\Users\\demo\\dev\\mall-api"],
        position,
      });
    }, dropPos);
    await expect(page.locator('[data-testid="new-task-dialog"]')).toBeVisible({ timeout: 3000 });
    await expect(page.locator('[data-testid="new-task-name"]')).toHaveValue("mall-api");
    await expect(page.locator('[data-testid="new-task-cwd"]')).toHaveValue(
      "C:\\Users\\demo\\dev\\mall-api",
    );
    await page.keyboard.press("Escape");
    await expect(page.locator('[data-testid="new-task-dialog"]')).toHaveCount(0);

    // 3) 设置 → 终端页支持切换「新建任务插入位置:顶部 / 尾部」
    await page.locator('[data-testid="settings-btn"]').click();
    await page.locator('[data-testid="settings-tab-terminal"]').click();
    const posSelect = page.locator('[data-testid="select-new-task-position"]');
    await expect(posSelect).toHaveValue("bottom");
    await posSelect.selectOption("top");
    await posSelect.selectOption("bottom");
    const posCalls = await page.evaluate(
      () => (window as unknown as { __posCalls__: string[] }).__posCalls__,
    );
    expect(posCalls).toEqual(["top", "bottom"]);
  });

  test("Antigravity (agy) 与 Grok 深度适配:CLI 检测列表、状态栏实时渲染及详情浮层", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page, { taskName: "agent-deep-task" });
    await page.addInitScript(() => {
      const w = window as MockWindow;
      (w as unknown as { __mockAgentKind__: string }).__mockAgentKind__ = "agy";
      const orig = w.__TAURI_INTERNALS__!.invoke;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "detect_ai_clis") {
          return Promise.resolve([
            { name: "claude", installed: true, path: "/usr/local/bin/claude" },
            { name: "codex", installed: false, path: null },
            { name: "agy", installed: true, path: "/Users/demo/.local/bin/agy" },
            { name: "grok", installed: true, path: "/Users/demo/.grok/bin/grok" },
          ]);
        }
        if (cmd === "get_terminal_cwd") {
          return Promise.resolve("/Users/demo/dev/VibeTerm");
        }
        if (cmd === "detect_agent_for_terminal") {
          return Promise.resolve(
            (w as unknown as { __mockAgentKind__: string }).__mockAgentKind__,
          );
        }
        if (cmd === "get_agy_session_by_cwd" || cmd === "get_agy_session") {
          return Promise.resolve({
            session_id: "agy-conv-001",
            cwd: "/Users/demo/dev/VibeTerm",
            model: "gemini-4-neon",
            effort: "xhigh",
            context_tokens: 188743,
            context_window: 1048576,
            context_used_pct: 18.0,
            tokens_per_min_recent: 2400,
            burn_rate_level: "moderate",
            turn_done: false,
            last_turn_id: null,
          });
        }
        if (cmd === "get_grok_session_by_cwd" || cmd === "get_grok_session") {
          return Promise.resolve({
            session_id: "grok-sess-002",
            cwd: "/Users/demo/dev/VibeTerm",
            model: "grok-4.5",
            effort: "high",
            context_tokens: null,
            context_window: 256000,
            context_used_pct: 14.0,
            turn_count: 5,
            turn_done: false,
            last_turn_id: null,
          });
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");

    // 1) 状态栏识别到 agy 终端 → 自动切换 agy profile 显示 neon / xhigh / ctx 18% / burn 2.4k
    const bar = page.locator('[data-testid="status-bar"]');
    await expect(bar).toBeVisible({ timeout: 5000 });
    await expect(bar).toContainText("neon");
    await expect(bar).toContainText("xhigh");
    await expect(bar).toContainText("18%");
    await expect(bar).toContainText("2.4k");

    // 展开 ⓘ 详情浮层校验 Antigravity 会话面板
    await page.locator('[data-status-toggle="true"]').click();
    const pop = page.locator('[data-status-popover="true"]');
    await expect(pop).toBeVisible();
    await expect(pop).toContainText("gemini-4-neon");
    await expect(pop).toContainText("google-antigravity");
    await expect(pop).toContainText("agy-conv-001");
    await page.keyboard.press("Escape");

    // 2) 切换到 grok 终端 → 自动切换 grok profile 显示 grok 4.5 / high / ctx 14%
    await page.evaluate(() => {
      const w = window as MockWindow;
      (w as unknown as { __mockAgentKind__: string }).__mockAgentKind__ = "grok";
    });
    await expect(bar).toContainText("grok 4.5", { timeout: 6000 });
    await expect(bar).toContainText("high");
    await expect(bar).toContainText("14%");

    await page.locator('[data-status-toggle="true"]').click();
    await expect(pop).toBeVisible();
    await expect(pop).toContainText("grok-4.5");
    await expect(pop).toContainText("xai");
    await expect(pop).toContainText("grok-sess-002");
    await page.keyboard.press("Escape");

    // 3) 设置 → AI CLI 页展示 claude / codex / agy / grok 四家检测状态,且 状态栏设置页含 Antigravity 与 Grok profile
    await page.locator('[data-testid="settings-btn"]').click();
    await page.locator('[data-testid="settings-tab-cli"]').click();
    await expect(page.locator('[data-testid="cli-row-agy"]')).toHaveAttribute(
      "data-installed",
      "true",
    );
    await expect(page.locator('[data-testid="cli-row-grok"]')).toHaveAttribute(
      "data-installed",
      "true",
    );

    await page.locator('[data-testid="settings-tab-statusline"]').click();
    await expect(page.locator('[data-testid="settings-panel"]')).toContainText("Antigravity");
    await expect(page.locator('[data-testid="settings-panel"]')).toContainText("Grok");
  });

  test("工头 → 军团二级折叠树:子任务折叠/黄灯上浮、验证与冲突雷达徽章、过滤栏及一键清理", async ({
    page,
  }) => {
    await installTauriMock(page);
    await page.addInitScript(() => {
      type W = Window & {
        __cleanupCalls__: Array<number | null>;
        __maxWorkerCalls__: number[];
        __TAURI_INTERNALS__: {
          invoke: (cmd: string, args?: Record<string, unknown>) => Promise<unknown>;
        };
      };
      const w = window as unknown as W;
      w.__cleanupCalls__ = [];
      w.__maxWorkerCalls__ = [];
      const orig = w.__TAURI_INTERNALS__.invoke;
      const fleetTasks = [
        {
          id: 1,
          name: "主工头",
          cwd: "/Users/demo/dev/app",
          status: "running",
          terminal_ids: [1],
          location: { kind: "MainWorkspace" },
          split_tree: { kind: "leaf", slot_id: 0 },
          worktree: null,
          agent_kind: "claude",
          last_output: null,
          notify_muted: false,
          effort: null,
          parent_task_id: null,
          status_pill: null,
          verify_status: null,
          conflict_files: null,
        },
        {
          id: 2,
          name: "认证模块修复",
          cwd: "/Users/demo/.vibeterm/worktrees/app-1234/vt-auth-1",
          status: "waiting_input",
          terminal_ids: [2],
          location: { kind: "MainWorkspace" },
          split_tree: { kind: "leaf", slot_id: 0 },
          worktree: {
            repo_path: "/Users/demo/dev/app",
            worktree_path: "/Users/demo/.vibeterm/worktrees/app-1234/vt-auth-1",
            branch: "vt/auth-1",
            head: "abc123",
            is_dirty: true,
            ahead: 1,
            behind: 0,
            status_updated_at: 1000,
          },
          agent_kind: "codex",
          last_output: "Approve command?",
          notify_muted: true,
          effort: null,
          parent_task_id: 1,
          status_pill: "⚠ needs approval",
          verify_status: "failed",
          conflict_files: ["src/auth.rs"],
        },
        {
          id: 3,
          name: "单测补全",
          cwd: "/Users/demo/.vibeterm/worktrees/app-1234/vt-tests-2",
          status: "done",
          terminal_ids: [3],
          location: { kind: "MainWorkspace" },
          split_tree: { kind: "leaf", slot_id: 0 },
          worktree: {
            repo_path: "/Users/demo/dev/app",
            worktree_path: "/Users/demo/.vibeterm/worktrees/app-1234/vt-tests-2",
            branch: "vt/tests-2",
            head: "def456",
            is_dirty: false,
            ahead: 1,
            behind: 0,
            status_updated_at: 1000,
          },
          agent_kind: "agy",
          last_output: "All tests green",
          notify_muted: true,
          effort: null,
          parent_task_id: 1,
          status_pill: "✓ verified",
          verify_status: "passed",
          conflict_files: null,
        },
      ];
      w.__TAURI_INTERNALS__.invoke = (cmd, args) => {
        if (cmd === "list_tasks") return Promise.resolve(fleetTasks);
        if (cmd === "get_active_task") return Promise.resolve(1);
        if (cmd === "cleanup_done_workers") {
          const pid = (args?.parentId as number | null | undefined) ?? null;
          w.__cleanupCalls__.push(pid);
          return Promise.resolve(1);
        }
        if (cmd === "set_max_concurrent_workers") {
          w.__maxWorkerCalls__.push(Number(args?.count));
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");

    // 1) 父工头行展示折叠按钮与军团聚合摘要胶囊,子任务缩进挂载并展示验证/冲突/进度胶囊
    await expect(page.locator('[data-testid="task-filter-bar"]')).toBeVisible();
    await expect(page.locator('[data-testid="task-fleet-summary-1"]')).toBeVisible();
    await expect(page.locator('[data-testid="task-item-2"]')).toHaveAttribute(
      "data-parent-task-id",
      "1",
    );
    await expect(page.locator('[data-testid="task-verify-badge-2"]')).toHaveAttribute(
      "data-verify-status",
      "failed",
    );
    await expect(page.locator('[data-testid="task-verify-badge-3"]')).toHaveAttribute(
      "data-verify-status",
      "passed",
    );
    await expect(page.locator('[data-testid="task-conflict-badge-2"]')).toContainText("⚡1");
    await expect(page.locator('[data-testid="task-status-pill-3"]')).toContainText("✓ verified");

    // 2) 折叠父工头后子任务隐藏,再次点击展开恢复
    await page.locator('[data-testid="task-collapse-btn-1"]').click();
    await expect(page.locator('[data-testid="task-item-2"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="task-item-3"]')).toHaveCount(0);
    await page.locator('[data-testid="task-collapse-btn-1"]').click();
    await expect(page.locator('[data-testid="task-item-2"]')).toBeVisible();
    await expect(page.locator('[data-testid="task-item-3"]')).toBeVisible();

    // 3) 过滤栏:切「待介入」仅显示主工头 + 黄灯冲突子任务 #2,隐藏已完成子任务 #3
    await page.locator('[data-testid="task-filter-attention"]').click();
    await expect(page.locator('[data-testid="task-item-1"]')).toBeVisible();
    await expect(page.locator('[data-testid="task-item-2"]')).toBeVisible();
    await expect(page.locator('[data-testid="task-item-3"]')).toHaveCount(0);

    // 切「已完成」仅显示主工头 + 已验证完成子任务 #3
    await page.locator('[data-testid="task-filter-done"]').click();
    await expect(page.locator('[data-testid="task-item-3"]')).toBeVisible();
    await expect(page.locator('[data-testid="task-item-2"]')).toHaveCount(0);
    await page.locator('[data-testid="task-filter-all"]').click();

    // 4) 一键清理已完成子任务按钮 + 设置页最大并发数调节
    await page.locator('[data-testid="fleet-cleanup-done-btn"]').click();
    const cleanupCalls = await page.evaluate(
      () => (window as unknown as { __cleanupCalls__: Array<number | null> }).__cleanupCalls__,
    );
    expect(cleanupCalls).toEqual([null]);

    await page.locator('[data-testid="settings-btn"]').click();
    await page.locator('[data-testid="settings-tab-terminal"]').click();
    const maxInput = page.locator('[data-testid="input-max-concurrent-workers"]');
    await expect(maxInput).toHaveValue("6");
    await maxInput.fill("10");
    await maxInput.dispatchEvent("input");
    const maxCalls = await page.evaluate(
      () => (window as unknown as { __maxWorkerCalls__: number[] }).__maxWorkerCalls__,
    );
    expect(maxCalls).toContain(10);
  });

  test("切换任务自动回焦终端输入框、Queued 子任务免提前挂载且不误计完成、>12 任务冷启动快照保全", async ({
    page,
  }) => {
    await installTauriMock(page);
    await page.addInitScript(() => {
      const w = window as unknown as MockWindow & {
        __spawnedTaskIds__: number[];
        __savedScrollbacks__: Array<Array<{ key: string; data: string }>>;
      };
      w.__spawnedTaskIds__ = [];
      w.__savedScrollbacks__ = [];
      let nextTid = 100;
      const orig = w.__TAURI_INTERNALS__!.invoke;

      // 构造 14 个任务:1..13 为顶层任务,14 为处于 queued 排队态的子任务
      const manyTasks: Array<Record<string, unknown>> = [];
      const initialScrollback: Record<string, string> = {};
      for (let i = 1; i <= 13; i++) {
        manyTasks.push({
          id: i,
          name: `Task-${i}`,
          cwd: `/Users/demo/dev/proj-${i}`,
          status: "idle",
          terminal_ids: [],
          location: { kind: "MainWorkspace" },
          split_tree: { kind: "leaf", slot_id: 0 },
          notify_muted: false,
          parent_task_id: null,
        });
        initialScrollback[`${i}:0`] = `RESTORED_HISTORY_${i}`;
      }
      manyTasks.push({
        id: 14,
        name: "Queued-Worker",
        cwd: "/Users/demo/.vibeterm/worktrees/proj-1/vt-queued",
        status: "idle",
        terminal_ids: [],
        location: { kind: "MainWorkspace" },
        split_tree: { kind: "leaf", slot_id: 0 },
        notify_muted: true,
        parent_task_id: 1,
        status_pill: "queued (#1)",
        verify_status: "pending",
        worker_phase: "queued",
      });

      w.__TAURI_INTERNALS__!.invoke = (cmd, args) => {
        if (cmd === "list_tasks") return Promise.resolve(manyTasks);
        if (cmd === "get_active_task") return Promise.resolve(1);
        if (cmd === "load_scrollback") return Promise.resolve(initialScrollback);
        if (cmd === "save_scrollback") {
          w.__savedScrollbacks__.push(
            (args?.entries as Array<{ key: string; data: string }>) ?? [],
          );
          return Promise.resolve(null);
        }
        if (cmd === "spawn_terminal_in_task") {
          const tid = Number(args?.taskId);
          w.__spawnedTaskIds__.push(tid);
          return Promise.resolve({ terminal_id: nextTid++, sink_id: 1, created: true });
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    await page.locator('[data-testid="split-slot-1-0"] [data-terminal-id]').waitFor({
      state: "attached",
      timeout: 10_000,
    });

    // 1) Queued 排队态子任务(#14)不得提前挂载 <Terminal>,也不得出现在一键清理计数或已完成计数中
    await expect(page.locator('[data-testid="fleet-cleanup-done-btn"]')).toHaveCount(0);
    await expect(page.locator('[data-testid="task-filter-done"]')).toContainText("0");
    const spawnedBefore = await page.evaluate(
      () => (window as unknown as { __spawnedTaskIds__: number[] }).__spawnedTaskIds__,
    );
    expect(spawnedBefore).not.toContain(14);
    expect(spawnedBefore.length).toBeLessThanOrEqual(12);

    // 2) 点击侧栏切换到任务 #2 后,光标(document.activeElement)必须自动落入任务 #2 的 .xterm-helper-textarea
    await page.locator('[data-testid="task-item-2"]').click();
    await page.locator('[data-testid="split-slot-2-0"] [data-terminal-id]').waitFor({
      state: "attached",
      timeout: 10_000,
    });
    await expect(async () => {
      const focusedInTask2 = await page.evaluate(() => {
        const ae = document.activeElement;
        const pane2 = document.querySelector('[data-testid="task-pane-2"]');
        return Boolean(
          ae &&
            ae.classList.contains("xterm-helper-textarea") &&
            pane2 &&
            pane2.contains(ae),
        );
      });
      expect(focusedInTask2).toBe(true);
    }).toPass({ timeout: 3000 });

    // 3) 触发 pagehide 自动保存快照时,因 >12 上限尚未挂载的第 13 个任务的冷启动快照必须完整保留,不被清空
    await page.evaluate(() => {
      window.dispatchEvent(new Event("pagehide"));
    });
    await expect(async () => {
      const hasTask13History = await page.evaluate(() => {
        const saves = (
          window as unknown as {
            __savedScrollbacks__: Array<Array<{ key: string; data: string }>>;
          }
        ).__savedScrollbacks__;
        if (saves.length === 0) return false;
        const last = saves[saves.length - 1]!;
        return last.some((e) => e.key === "13:0" && e.data.includes("RESTORED_HISTORY_13"));
      });
      expect(hasTask13History).toBe(true);
    }).toPass({ timeout: 3000 });
  });

  test("真实 DOM 点击链接:OSC 8 file:///vscode:// 在鼠标追踪+实时重绘下可靠打开且不漏转义码,普通单击弹出「打开 ↗」胶囊", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page, { taskName: "real-link-clicks" });
    await page.addInitScript(() => {
      const w = window as MockWindow;
      const extCalls: Array<{ target: string; cwd: unknown }> = [];
      (w as unknown as { __realLinkCalls__: typeof extCalls }).__realLinkCalls__ = extCalls;
      const orig = w.__TAURI_INTERNALS__!.invoke;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "get_terminal_cwd") {
          return Promise.resolve("/Users/mt/dev/VibeTerm");
        }
        if (cmd === "open_external") {
          extCalls.push({ target: String(args?.target ?? ""), cwd: args?.cwd ?? null });
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });

    // 写入多行真实场景链接并同时开启全屏 TUI 鼠标追踪(?1000h + ?1006h):
    // Row 0: OSC 8 file:// 超链接(显示文字仅 `quick-select.tsx`,无 `/`) + OSC 8 vscode://file/ 深链
    // Row 1: 明文 file:///... + 含 `@` 作用域相对路径 + 裸文件名:行号
    // Row 2: 括号内 `...` 截断路径 `(/Users/mt/dev/TeraHi...)`
    // Row 3: 动态计时行(在 mousedown 与 mouseup 之间重绘,复现 TUI 60fps 刷新清空 Linkifier._currentLink 竞态)
    await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { reset: () => void; write: (s: string, cb?: () => void) => void };
      };
      const term = host.__vibeterm_term__;
      term.reset();
      const payload = [
        "\x1b[?1000h\x1b[?1006h",
        "See \x1b]8;;file:///Users/mt/dev/VibeTerm/web/packages/ui-core/src/terminal/quick-select.tsx#L12\x07\x1b[4mquick-select.tsx\x1b[24m\x1b]8;;\x07 and \x1b]8;;vscode://file/Users/mt/dev/VibeTerm/src/main.rs:42:10\x07main.rs\x1b]8;;\x07\r\n",
        "Doc file:///tmp/README.md#L5 @vibeterm/ui-core/index.ts:18 Cargo.toml:9\r\n",
        "Ran 2 commands (/Users/mt/dev/TeraHi... · running)\r\n",
        "spinner: tick-0",
      ].join("");
      await new Promise<void>((r) => term.write(payload, r));
      (window as MockWindow).__ptyWrites__!.length = 0;
    });

    // 辅助函数:在无前置 mousemove 的情况下对 (col0, row0) 派发真实 DOM mousedown + (可选重绘) + mouseup
    const clickCell = async (
      col0: number,
      row0: number,
      opts: { mod: boolean; redrawBetween?: boolean },
    ) => {
      await page.evaluate(
        async ({ c0, r0, mod, redrawBetween }) => {
          const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
            __vibeterm_term__: {
              cols: number;
              rows: number;
              write: (s: string, cb?: () => void) => void;
            };
          };
          const term = host.__vibeterm_term__;
          const screen = host.querySelector(".xterm-screen") as HTMLElement;
          const rect = screen.getBoundingClientRect();
          const cellW = rect.width / term.cols;
          const cellH = rect.height / term.rows;
          const x = rect.left + (c0 + 0.5) * cellW;
          const y = rect.top + (r0 + 0.5) * cellH;
          screen.dispatchEvent(
            new MouseEvent("mousedown", {
              button: 0,
              detail: 1,
              clientX: x,
              clientY: y,
              ctrlKey: mod,
              metaKey: mod,
              bubbles: true,
              cancelable: true,
            }),
          );
          if (redrawBetween) {
            await new Promise<void>((r) =>
              term.write("\x1b[4;1Hspinner: tick-1-redraw", r),
            );
          }
          screen.dispatchEvent(
            new MouseEvent("mouseup", {
              button: 0,
              detail: 1,
              clientX: x,
              clientY: y,
              ctrlKey: mod,
              metaKey: mod,
              bubbles: true,
              cancelable: true,
            }),
          );
        },
        { c0: col0, r0: row0, mod: opts.mod, redrawBetween: Boolean(opts.redrawBetween) },
      );
    };

    // 1) Cmd/Ctrl+Click 点击 Row 0 的 OSC 8 `quick-select.tsx`(col 6)且中间发生 TUI 重绘:
    //    必须成功打开一次,且不得向开启了 ?1000h/?1006h 的 PTY 泄漏任何鼠标转义序列!
    await clickCell(6, 0, { mod: true, redrawBetween: true });
    // 2) Cmd/Ctrl+Click 点击 Row 0 的 OSC 8 `vscode://file/...` (`main.rs` 起始于 "See quick-select.tsx and " = col 25)
    await clickCell(26, 0, { mod: true });
    // 3) Cmd/Ctrl+Click 点击 Row 1 的明文 `file:///...` (col 10)、`@vibeterm/ui-core/...` (col 35)、裸 `Cargo.toml:9` (col 62)
    await clickCell(10, 1, { mod: true });
    await clickCell(35, 1, { mod: true });
    await clickCell(62, 1, { mod: true });

    await expect(async () => {
      const calls = await page.evaluate(
        () =>
          (window as unknown as { __realLinkCalls__: Array<{ target: string; cwd: unknown }> })
            .__realLinkCalls__,
      );
      expect(calls).toEqual([
        {
          target:
            "file:///Users/mt/dev/VibeTerm/web/packages/ui-core/src/terminal/quick-select.tsx#L12",
          cwd: null,
        },
        {
          target: "file:///Users/mt/dev/VibeTerm/src/main.rs:42:10",
          cwd: null,
        },
        {
          target: "file:///tmp/README.md#L5",
          cwd: null,
        },
        {
          target: "@vibeterm/ui-core/index.ts",
          cwd: "/Users/mt/dev/VibeTerm",
        },
        {
          target: "Cargo.toml",
          cwd: "/Users/mt/dev/VibeTerm",
        },
      ]);
    }).toPass({ timeout: 3000 });

    // 验证 Cmd/Ctrl+Click 打开链接期间 0 字节鼠标追踪转义序列写入 PTY
    expect(await decodedPtyWrites(page)).toBe("");

    // 4) 普通左键单击(不按 Cmd/Ctrl)Row 2 的 `(/Users/mt/dev/TeraHi...`:
    //    不误触直接弹窗,而是立即弹出「打开 ↗」提示胶囊;点击胶囊中的按钮即可单手打开!
    await clickCell(20, 2, { mod: false });
    const hintPill = page.locator('[data-testid="terminal-link-hint"]');
    await expect(hintPill).toBeVisible({ timeout: 2000 });
    await page.locator('[data-testid="terminal-link-hint-open"]').click();
    await expect(hintPill).toHaveCount(0);
    await expect(async () => {
      const calls = await page.evaluate(
        () =>
          (window as unknown as { __realLinkCalls__: Array<{ target: string; cwd: unknown }> })
            .__realLinkCalls__,
      );
      expect(calls[calls.length - 1]).toEqual({
        target: "/Users/mt/dev/TeraHi...",
        cwd: null,
      });
    }).toPass({ timeout: 3000 });
  });

  test("PromptPicker 多行模板:开启 ?2004h 时包裹 Bracketed Paste 且 CJK 跨行 {{cursor}} 按字素精准回退,未开启时安全折叠换行", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page, { taskName: "prompt-multiline" });
    await page.addInitScript(() => {
      const w = window as MockWindow;
      const orig = w.__TAURI_INTERNALS__!.invoke;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "detect_agent_for_terminal") {
          return Promise.resolve("claude");
        }
        if (cmd === "get_prompts") {
          return Promise.resolve({
            schema_version: 3,
            prompts: [
              {
                id: "grill-align",
                name: "grill-align",
                content:
                  "Before writing any code, align with me so zero hidden assumptions remain:\n1. Restate my core goal, the underlying problem, and the smallest change that solves it in plain words.\n2. Map open decisions as a design tree. Look up codebase facts yourself instead of asking me what the repo can tell you.\n3. Ask only the current frontier of unresolved decisions in one concise numbered round, giving your recommended option and its trade-off for each (so \"yes\" accepts your recommendation). Wait for my reply before touching code.\n\nGoal / Idea:\n{{cursor}}",
                kind: "agent",
                shortcut: null,
              },
              {
                id: "cjk-multiline-cursor",
                name: "CJK 多行光标定位",
                content: "诊断问题:\n报错: {{cursor}}\n文件: 中文",
                kind: "agent",
                shortcut: null,
              },
            ],
          });
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    await page.locator('[data-terminal-id="1"]').waitFor({ state: "attached", timeout: 10_000 });

    // 1) 模拟 Claude Code / Codex / zsh 开启 Bracketed Paste (?2004h)
    await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { reset: () => void; write: (s: string, cb?: () => void) => void };
      };
      host.__vibeterm_term__.reset();
      await new Promise<void>((r) => host.__vibeterm_term__.write("\x1b[?2004h", r));
      (window as MockWindow).__ptyWrites__!.length = 0;
    });

    const picker = page.locator('[data-testid="prompt-picker"]');
    await expect(async () => {
      await page.keyboard.press("Control");
      await page.keyboard.press("Control");
      await expect(picker).toBeVisible({ timeout: 400 });
    }).toPass({ timeout: 5000 });

    // 内置预设 grill-align 正常显示且支持按分类检索
    await expect(page.locator('[data-testid="prompt-picker-item-grill-align"]')).toBeVisible();
    await page.locator('[data-testid="prompt-picker-item-cjk-multiline-cursor"]').click();
    await expect(picker).toBeHidden({ timeout: 2000 });

    // 验证:① Agent 模板绝不发 Ctrl+U (\x15);② 多行内容包裹 \x1b[200~...\x1b[201~ 且 \n 归一为 \r;
    // ③ "\n文件: 中文" 共 7 个字素簇(而非 9 列宽或 0),精确发送 7 次 \x1b[D!
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toBe(
        "\x1b[200~诊断问题:\r报错: \r文件: 中文\x1b[201~" + "\x1b[D".repeat(7),
      );
    }).toPass({ timeout: 3000 });

    // 2) 模拟旧环境关闭 Bracketed Paste (?2004l):多行模板必须自动折叠换行为空格,绝不写入裸 \r / \n 误触发回车
    await page.evaluate(async () => {
      const host = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void };
      };
      await new Promise<void>((r) => host.__vibeterm_term__.write("\x1b[?2004l", r));
      (window as MockWindow).__ptyWrites__!.length = 0;
    });

    await expect(async () => {
      await page.keyboard.press("Control");
      await page.keyboard.press("Control");
      await expect(picker).toBeVisible({ timeout: 400 });
    }).toPass({ timeout: 5000 });
    await page.locator('[data-testid="prompt-picker-item-cjk-multiline-cursor"]').click();
    await expect(picker).toBeHidden({ timeout: 2000 });

    await expect(async () => {
      // "文件: 中文" 折叠换行后右侧共 6 个字素簇,无任何 \r / \n 字节
      expect(await decodedPtyWrites(page)).toBe("诊断问题: 报错: 文件: 中文" + "\x1b[D".repeat(6));
    }).toPass({ timeout: 3000 });
  });

  test("切换任务窗口:隐藏期 DEC 2026 输出与滚动条脱同步回归(滑块停底不跑顶,滚轮不跳最顶端)", async ({
    page,
  }) => {
    await installTauriMock(page);
    await page.addInitScript(() => {
      const w = window as MockWindow;
      const orig = w.__TAURI_INTERNALS__!.invoke;
      let nextTermId = 10;
      const tasks = [
        {
          id: 1,
          name: "task-alpha",
          cwd: "/tmp/alpha",
          status: "idle",
          terminal_ids: [],
          location: { kind: "MainWorkspace" },
          last_output: null,
          agent_kind: "agy",
          worktree: null,
          effort: null,
          split_tree: { kind: "leaf", slot_id: 0 },
          pinned: false,
        },
        {
          id: 2,
          name: "task-beta",
          cwd: "/tmp/beta",
          status: "idle",
          terminal_ids: [],
          location: { kind: "MainWorkspace" },
          last_output: null,
          agent_kind: "claude",
          worktree: null,
          effort: null,
          split_tree: { kind: "leaf", slot_id: 0 },
          pinned: false,
        },
      ];
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") return Promise.resolve(tasks);
        if (cmd === "get_active_task") return Promise.resolve(1);
        if (cmd === "spawn_terminal_in_task") {
          return Promise.resolve({ terminal_id: nextTermId++, sink_id: null, created: true });
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    const host1 = page.locator('[data-testid="task-pane-1"] [data-testid="terminal-host"]');
    const host2 = page.locator('[data-testid="task-pane-2"] [data-testid="terminal-host"]');
    await expect(host1).toBeVisible({ timeout: 10_000 });
    await expect(host2).toBeAttached({ timeout: 10_000 });

    // 1) 切到 task-beta,写入少量初始输出并触碰滚动以写入 xterm _latestYDisp
    await page.locator('[data-testid="task-item-2"]').click();
    await expect(host2).toBeVisible({ timeout: 5000 });
    await page.evaluate(async () => {
      const h2 = document.querySelector(
        '[data-testid="task-pane-2"] [data-testid="terminal-host"]',
      ) as HTMLElement & {
        __vibeterm_term__: {
          write: (s: string, cb?: () => void) => void;
          scrollLines: (n: number) => void;
          scrollToBottom: () => void;
        };
      };
      const t2 = h2.__vibeterm_term__;
      const init = Array.from({ length: 40 }, (_, i) => `init-${i + 1}`).join("\r\n") + "\r\n";
      await new Promise<void>((r) => t2.write(init, r));
      t2.scrollLines(-2);
      t2.scrollToBottom();
    });
    await page.waitForTimeout(80);

    // 2) 切回 task-alpha(令 task-beta 进入 display:none + 释放 WebGL)
    await page.locator('[data-testid="task-item-1"]').click();
    await expect(host1).toBeVisible({ timeout: 5000 });
    await page.waitForTimeout(80);

    // 3) task-beta 隐藏期间收到 260 行 DEC 2026 同步输出(claude/agy/codex 真实形态)
    await page.evaluate(async () => {
      const h2 = document.querySelector(
        '[data-testid="task-pane-2"] [data-testid="terminal-host"]',
      ) as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void };
      };
      const t2 = h2.__vibeterm_term__;
      const burst =
        Array.from({ length: 260 }, (_, i) => `agent-stream-line-${i + 1}`).join("\r\n") + "\r\n";
      await new Promise<void>((r) => t2.write(`\x1b[?2026h${burst}\x1b[?2026l`, r));
    });
    await page.waitForTimeout(80);

    // 4) 切回 task-beta:滚动条滑块必须贴底(非 0px 顶部),且轻轻滚动滚轮绝不跳回顶端
    await page.locator('[data-testid="task-item-2"]').click();
    await expect(host2).toBeVisible({ timeout: 5000 });
    await page.waitForTimeout(160);

    const afterSwitch = await page.evaluate(() => {
      const h2 = document.querySelector(
        '[data-testid="task-pane-2"] [data-testid="terminal-host"]',
      ) as HTMLElement & {
        __vibeterm_term__: {
          buffer: { active: { baseY: number; viewportY: number } };
          _core: {
            _viewport: {
              _scrollableElement: {
                getScrollPosition: () => { scrollTop: number };
                getScrollDimensions: () => { height: number; scrollHeight: number };
              };
            };
          };
        };
      };
      const t2 = h2.__vibeterm_term__;
      const se = t2._core._viewport._scrollableElement;
      const slider = h2.querySelector(".xterm-vertical .xterm-slider") as HTMLElement | null;
      return {
        baseY: t2.buffer.active.baseY,
        viewportY: t2.buffer.active.viewportY,
        scrollTop: se.getScrollPosition().scrollTop,
        maxTop: Math.max(0, se.getScrollDimensions().scrollHeight - se.getScrollDimensions().height),
        sliderTopPx: slider ? parseFloat(slider.style.top || "0") : -1,
      };
    });
    expect(afterSwitch.baseY).toBeGreaterThan(200);
    expect(afterSwitch.viewportY).toBe(afterSwitch.baseY);
    expect(afterSwitch.sliderTopPx).toBeGreaterThan(100);
    expect(Math.abs(afterSwitch.scrollTop - afterSwitch.maxTop)).toBeLessThan(30);

    // 5) 即使底层 _scrollableElement 因极端竞态被钳制到 scrollTop=0(滑块在顶部),
    //    capture-phase wheel 守卫必须在滚轮增量计算前瞬时对齐,绝不把视口弹到最顶端!
    await page.evaluate(() => {
      const h2 = document.querySelector(
        '[data-testid="task-pane-2"] [data-testid="terminal-host"]',
      ) as HTMLElement & {
        __vibeterm_term__: {
          _core: {
            _viewport: {
              _suppressOnScrollHandler: boolean;
              _scrollableElement: {
                setScrollPosition: (p: { scrollTop: number }) => void;
              };
            };
          };
        };
      };
      const vp = h2.__vibeterm_term__._core._viewport;
      vp._suppressOnScrollHandler = true;
      vp._scrollableElement.setScrollPosition({ scrollTop: 0 });
      vp._suppressOnScrollHandler = false;
    });

    const box = await host2.boundingBox();
    expect(box).not.toBeNull();
    await page.mouse.move(box!.x + box!.width / 2, box!.y + box!.height / 2);
    await page.mouse.wheel(0, -15);
    await page.waitForTimeout(80);

    const afterWheel = await page.evaluate(() => {
      const h2 = document.querySelector(
        '[data-testid="task-pane-2"] [data-testid="terminal-host"]',
      ) as HTMLElement & {
        __vibeterm_term__: {
          buffer: { active: { baseY: number; viewportY: number } };
        };
      };
      const buf = h2.__vibeterm_term__.buffer.active;
      return { baseY: buf.baseY, viewportY: buf.viewportY };
    });
    // 从底部向上微滚不应超过 ~20 行,绝不能跳到最顶端(viewportY ≈ 0)
    expect(afterWheel.viewportY).toBeGreaterThan(afterWheel.baseY - 30);
  });

  test("切换任务如切换浏览器标签:复用同一 WebGL 画布、0 冗余 resize_pty、隐藏期暂停渲染且切回单帧贴底就绪", async ({
    page,
  }) => {
    await installTauriMock(page);
    await page.addInitScript(() => {
      const w = window as MockWindow & { __resizePtyCount__?: number };
      w.__resizePtyCount__ = 0;
      const orig = w.__TAURI_INTERNALS__!.invoke;
      let nextTermId = 1;
      w.__TAURI_INTERNALS__!.invoke = (cmd: string, args?: Record<string, unknown>) => {
        if (cmd === "list_tasks") {
          return Promise.resolve([
            {
              id: 1,
              name: "tab-alpha",
              cwd: "/tmp/a",
              status: "idle",
              terminal_ids: [],
              location: { kind: "MainWorkspace" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            },
            {
              id: 2,
              name: "tab-beta",
              cwd: "/tmp/b",
              status: "idle",
              terminal_ids: [],
              location: { kind: "MainWorkspace" },
              split_tree: { kind: "leaf", slot_id: 0 },
              notify_muted: false,
            },
          ]);
        }
        if (cmd === "get_active_task") return Promise.resolve(1);
        if (cmd === "spawn_terminal_in_task") {
          return Promise.resolve({ terminal_id: nextTermId++, sink_id: null, created: true });
        }
        if (cmd === "resize_pty") {
          w.__resizePtyCount__ = (w.__resizePtyCount__ ?? 0) + 1;
          return Promise.resolve(null);
        }
        return orig(cmd, args);
      };
    });

    await page.goto("/");
    const host1 = page.locator('[data-testid="task-pane-1"] [data-testid="terminal-host"]');
    const host2 = page.locator('[data-testid="task-pane-2"] [data-testid="terminal-host"]');
    await expect(host1).toBeVisible({ timeout: 10_000 });
    await expect(host2).toBeAttached({ timeout: 10_000 });

    // 1) 切到 tab-beta 写入初始输出并锁定其 WebGL <canvas> DOM 实例引用
    await page.locator('[data-testid="task-item-2"]').click();
    await expect(host2).toBeVisible({ timeout: 5000 });
    await expect(host2.locator("canvas").first()).toBeVisible({ timeout: 5000 });
    await page.evaluate(async () => {
      const h2 = document.querySelector(
        '[data-testid="task-pane-2"] [data-testid="terminal-host"]',
      ) as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void };
      };
      (window as unknown as { __betaCanvasRef__?: Element | null }).__betaCanvasRef__ =
        h2.querySelector("canvas");
      const init = Array.from({ length: 40 }, (_, i) => `beta-init-${i + 1}`).join("\r\n") + "\r\n";
      await new Promise<void>((r) => h2.__vibeterm_term__.write(init, r));
    });

    // 2) 切回 tab-alpha:tab-beta 保留排版尺寸与温热 canvas,且 RenderService 进入暂停态(0 后台绘制)
    await page.locator('[data-testid="task-item-1"]').click();
    await expect(host1).toBeVisible({ timeout: 5000 });
    await page.evaluate(async () => {
      (window as unknown as { __resizePtyCount__?: number }).__resizePtyCount__ = 0;
      const h2 = document.querySelector(
        '[data-testid="task-pane-2"] [data-testid="terminal-host"]',
      ) as HTMLElement & {
        __vibeterm_term__: {
          write: (s: string, cb?: () => void) => void;
          _core: { _renderService: { _isPaused: boolean } };
        };
      };
      // 隐藏期间写入 140 行同步输出
      const burst =
        Array.from({ length: 140 }, (_, i) => `bg-output-${i + 1}`).join("\r\n") + "\r\n";
      await new Promise<void>((r) =>
        h2.__vibeterm_term__.write(`\x1b[?2026h${burst}\x1b[?2026l`, r),
      );
    });

    const hiddenCheck = await page.evaluate(() => {
      const h2 = document.querySelector(
        '[data-testid="task-pane-2"] [data-testid="terminal-host"]',
      ) as HTMLElement & {
        __vibeterm_term__: { _core: { _renderService: { _isPaused: boolean } } };
      };
      return {
        paused: h2.__vibeterm_term__._core._renderService._isPaused,
        sameCanvas:
          h2.querySelector("canvas") ===
          (window as unknown as { __betaCanvasRef__?: Element | null }).__betaCanvasRef__,
        widthPx: h2.offsetWidth,
      };
    });
    expect(hiddenCheck.paused).toBe(true);
    expect(hiddenCheck.sameCanvas).toBe(true);
    expect(hiddenCheck.widthPx).toBeGreaterThan(200);

    // 3) 切回 tab-beta:无需额外等待,同一 WebGL canvas 直接复用、0 次多余 resize_pty、滚动条首帧贴底、焦点已落入终端
    await page.locator('[data-testid="task-item-2"]').click();
    const instantState = await page.evaluate(() => {
      const pane2 = document.querySelector('[data-testid="task-pane-2"]') as HTMLElement;
      const h2 = pane2.querySelector('[data-testid="terminal-host"]') as HTMLElement & {
        __vibeterm_term__: {
          buffer: { active: { baseY: number; viewportY: number } };
          _core: {
            _renderService: { _isPaused: boolean };
            _viewport: {
              _scrollableElement: {
                getScrollPosition: () => { scrollTop: number };
                getScrollDimensions: () => { height: number; scrollHeight: number };
              };
            };
          };
        };
      };
      const t2 = h2.__vibeterm_term__;
      const se = t2._core._viewport._scrollableElement;
      const slider = h2.querySelector(".xterm-vertical .xterm-slider") as HTMLElement | null;
      return {
        visible: getComputedStyle(pane2).visibility === "visible",
        sameCanvas:
          h2.querySelector("canvas") ===
          (window as unknown as { __betaCanvasRef__?: Element | null }).__betaCanvasRef__,
        paused: t2._core._renderService._isPaused,
        baseY: t2.buffer.active.baseY,
        viewportY: t2.buffer.active.viewportY,
        scrollTop: se.getScrollPosition().scrollTop,
        maxTop: Math.max(0, se.getScrollDimensions().scrollHeight - se.getScrollDimensions().height),
        sliderTopPx: slider ? parseFloat(slider.style.top || "0") : -1,
        focusedInPane2: Boolean(
          document.activeElement?.classList.contains("xterm-helper-textarea") &&
            pane2.contains(document.activeElement),
        ),
        resizePtyCount: (window as unknown as { __resizePtyCount__?: number }).__resizePtyCount__,
      };
    });
    expect(instantState.visible).toBe(true);
    expect(instantState.sameCanvas).toBe(true);
    expect(instantState.paused).toBe(false);
    expect(instantState.baseY).toBeGreaterThan(100);
    expect(instantState.viewportY).toBe(instantState.baseY);
    expect(instantState.sliderTopPx).toBeGreaterThan(100);
    expect(Math.abs(instantState.scrollTop - instantState.maxTop)).toBeLessThan(30);
    expect(instantState.focusedInPane2).toBe(true);
    expect(instantState.resizePtyCount).toBe(0);
  });

  test("IME 健壮性:上翻历史自动回底、搜索框防误关、预编辑框主题配色、孤立合成态自愈与点击不乱移光标", async ({
    page,
  }) => {
    await installTerminalWithPtyCapture(page);
    await page.goto("/");
    const host = page.locator('[data-terminal-id="1"]');
    await host.waitFor({ state: "attached", timeout: 10_000 });

    // 1) .xterm .composition-view 使用主题变量 --vt-term-bg/--vt-term-fg(不再硬编码 #000000)
    const compColors = await page.evaluate(() => {
      const rootStyle = getComputedStyle(document.documentElement);
      const view = document.querySelector(".xterm .composition-view") as HTMLElement | null;
      return {
        termBgVar: rootStyle.getPropertyValue("--vt-term-bg").trim(),
        termFgVar: rootStyle.getPropertyValue("--vt-term-fg").trim(),
        compBg: view ? getComputedStyle(view).backgroundColor : "",
        compShadow: view ? getComputedStyle(view).boxShadow : "",
      };
    });
    expect(compColors.termBgVar).not.toBe("");
    expect(compColors.termFgVar).not.toBe("");
    expect(compColors.compBg).not.toBe("rgb(0, 0, 0)");
    expect(compColors.compShadow).not.toBe("none");

    // 2) 上翻历史后打中文(keydown 229 / compositionstart)立即滚回底部,不滞留历史区
    const scrollAfterIme = await page.evaluate(async () => {
      const h = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: {
          write: (s: string, cb?: () => void) => void;
          scrollToTop: () => void;
          buffer: { active: { baseY: number; viewportY: number } };
        };
      };
      const t = h.__vibeterm_term__;
      const lines = Array.from({ length: 80 }, (_, i) => `history-line-${i + 1}`).join("\r\n") + "\r\n";
      await new Promise<void>((r) => t.write(lines, r));
      t.scrollToTop();
      const before = t.buffer.active.viewportY;
      const ta = h.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      const kd = new KeyboardEvent("keydown", { key: "Process", bubbles: true, cancelable: true });
      Object.defineProperty(kd, "keyCode", { get: () => 229 });
      ta.dispatchEvent(kd);
      return {
        before,
        after: t.buffer.active.viewportY,
        baseY: t.buffer.active.baseY,
      };
    });
    expect(scrollAfterIme.before).toBe(0);
    expect(scrollAfterIme.baseY).toBeGreaterThan(20);
    expect(scrollAfterIme.after).toBe(scrollAfterIme.baseY);

    // 3) 孤立 compositionstart 后 window.blur(如切桌面/切输入法漏发 compositionend)可正常恢复键盘输入,
    //    且 WKWebView 独立 insertFromComposition(语音听写等无 compositionstart 直出)可单次直达 PTY
    await page.evaluate(() => {
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      ta.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true }));
      window.dispatchEvent(new Event("blur"));
      ta.focus();
      ta.value += "语音直出";
      // Chromium 将未实现的 Level-2 inputType 归一为空串,用 defineProperty 模拟 WKWebView 真实派发
      const ev = new InputEvent("input", {
        data: "语音直出",
        inputType: "insertText",
        bubbles: true,
        composed: true,
      });
      Object.defineProperty(ev, "inputType", { get: () => "insertFromComposition" });
      ta.dispatchEvent(ev);
    });
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("语音直出");
    }).toPass({ timeout: 3000 });
    await page.keyboard.type("ok");
    await expect(async () => {
      expect(await decodedPtyWrites(page)).toContain("ok");
    }).toPass({ timeout: 3000 });

    // 3b) IME 合成期敲击修饰键(如切中英文)会复位 DoubleTap 序列,绝不误弹 PromptPicker
    await page.evaluate(() => {
      const ta = document.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      ta.focus();
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Control", bubbles: true }));
      window.dispatchEvent(new KeyboardEvent("keyup", { key: "Control", bubbles: true }));
      ta.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true }));
      ta.dispatchEvent(new CompositionEvent("compositionend", { data: "", bubbles: true }));
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Control", bubbles: true }));
      window.dispatchEvent(new KeyboardEvent("keyup", { key: "Control", bubbles: true }));
    });
    await expect(page.locator('[data-testid="prompt-picker"]')).toHaveCount(0);

    // 4) 合成期间鼠标单击输入行不触发点击移光标方向键序列(\x1b[D / \x1b[C)
    const beforeClickLen = (await decodedPtyWrites(page)).length;
    await page.evaluate(async () => {
      const h = document.querySelector('[data-terminal-id="1"]') as HTMLElement & {
        __vibeterm_term__: { write: (s: string, cb?: () => void) => void };
      };
      await new Promise<void>((r) => h.__vibeterm_term__.write("\x1b]133;A\x07> \x1b]133;B\x07abcdef", r));
      const ta = h.querySelector(".xterm-helper-textarea") as HTMLTextAreaElement;
      const screen = h.querySelector(".xterm-screen") as HTMLElement;
      const rect = screen.getBoundingClientRect();
      ta.focus();
      ta.dispatchEvent(new CompositionEvent("compositionstart", { bubbles: true }));
      h.dispatchEvent(
        new MouseEvent("mousedown", {
          button: 0,
          clientX: rect.left + 20,
          clientY: rect.bottom - 10,
          bubbles: true,
        }),
      );
      ta.dispatchEvent(new CompositionEvent("compositionend", { data: "", bubbles: true }));
      h.dispatchEvent(
        new MouseEvent("mouseup", {
          button: 0,
          detail: 1,
          clientX: rect.left + 20,
          clientY: rect.bottom - 10,
          bubbles: true,
        }),
      );
    });
    await page.waitForTimeout(100);
    const deltaAfterClick = (await decodedPtyWrites(page)).slice(beforeClickLen);
    expect(deltaAfterClick).not.toContain("\x1b[D");
    expect(deltaAfterClick).not.toContain("\x1b[C");

    // 5) 终端内搜索框(Windows UA 下 Mod=Control → Ctrl+F)在 IME 合成态按 Esc / Enter 绝不误关搜索框
    await page.locator(".xterm-helper-textarea").focus();
    await page.keyboard.press("Control+f");
    const searchBox = page.locator('[data-testid="terminal-search"]');
    const searchInput = page.locator('[data-testid="terminal-search-input"]');
    await expect(searchBox).toBeVisible({ timeout: 3000 });
    await page.evaluate(() => {
      const inp = document.querySelector('[data-testid="terminal-search-input"]') as HTMLInputElement;
      inp.focus();
      const escIme = new KeyboardEvent("keydown", { key: "Escape", bubbles: true, cancelable: true });
      Object.defineProperty(escIme, "keyCode", { get: () => 229 });
      inp.dispatchEvent(escIme);
      const enterIme = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
      Object.defineProperty(enterIme, "isComposing", { get: () => true });
      inp.dispatchEvent(enterIme);
    });
    await expect(searchBox).toBeVisible();
    // 真正非合成态 Esc 才正常关闭
    await searchInput.press("Escape");
    await expect(searchBox).toHaveCount(0);
  });
});
