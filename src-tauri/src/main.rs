//! VibeTerm — Tauri app 入口
//!
//! 本文件:AppState、Terminal/Tasks/Theme/Window IPC、setup 与各后台 tick。
//! 其余 IPC 与子系统按关注点拆在同级模块:
//!   menu(菜单栏 i18n)/ notify(通知+声音+完成轮询)/ events(G7 事件流)/
//!   git_ipc(git worktree/状态)/ updates(手动更新检查)/ agent_ipc(agent 嗅探查询)。

#![cfg_attr(
    all(not(debug_assertions), target_os = "windows"),
    windows_subsystem = "windows"
)]

use std::sync::Arc;

use tauri::{Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder};
use tracing_subscriber::EnvFilter;

use vibeterm_core::{TaskRegistry, TerminalRegistry};
use vibeterm_ipc::TaskLocation;

mod agent_ipc;
mod background;
mod bridge;
mod clipboard_files;
mod config_ipc;
mod fleet;
mod git_ipc;
mod menu;
mod notify;
mod pty_ipc;
mod skill_sync;
mod state;
mod tasks_ipc;
#[cfg(test)]
mod ts_export;
mod window_ipc;

// pub(crate) glob 重导出各模块项:main.rs 原有调用点 / generate_handler! 列表零改动,
// 跨模块的 `crate::xxx` 路径也经重导出继续成立。
pub(crate) use agent_ipc::*;
pub(crate) use bridge::*;
pub(crate) use config_ipc::*;
pub(crate) use git_ipc::*;
pub(crate) use menu::*;
pub(crate) use notify::*;
pub(crate) use pty_ipc::*;
pub(crate) use state::*;
pub(crate) use tasks_ipc::*;
pub(crate) use window_ipc::*;

/// 仓库主页(菜单 GitHub / Issues / 隐私说明链接的公共前缀)。
const GH_REPO_URL: &str = "https://github.com/fjlmcm/VibeTerm";

// ============================
// 日志
// ============================

/// 编译期默认日志 level。
///
/// - debug build: `info` — 开发期需看到 spawn/close 等生命周期事件
/// - release build: `warn` — 生产只保留错误与异常信号,降低噪声
///
/// 用户可用 `RUST_LOG` 覆盖,语义同 `tracing_subscriber::EnvFilter`:
///   - `RUST_LOG=debug` 全 crate 提到 debug
///   - `RUST_LOG=vibeterm_status=trace,info` 单 crate 详查
///   - `RUST_LOG=off` 完全静默
fn default_log_filter() -> &'static str {
    if cfg!(debug_assertions) {
        "info"
    } else {
        "warn"
    }
}

fn init_tracing() {
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(default_log_filter()));
    tracing_subscriber::fmt().with_env_filter(filter).init();
}

/// macOS `.app` 从 Finder 启动时只继承系统 PATH (/usr/bin:/bin:...),
/// 看不到 /opt/homebrew/bin、~/.local/bin、~/.cargo/bin、nvm node 等用户安装路径,
/// 导致 which::which("claude") / PTY spawn 找不到 AI CLI.
/// 修法: 调起用户 login shell (interactive) 抓 PATH 写回当前进程.
/// (npm `fix-path` 包同款思路, VS Code/Cursor/Atom 也都这么做)
/// macOS / Linux GUI 应用从 Finder / Dock / 桌面启动器打开时只继承精简系统 PATH(macOS 默认含 `/usr/local/bin`),
/// 缺少 `/opt/homebrew/bin`、`~/.local/bin`、`~/.cargo/bin`、nvm/fnm 等用户安装路径,
/// 导致 `which` 与子进程找不到 AI CLI。在单线程最早期抓取一次 login shell PATH 写回进程环境。
#[cfg(unix)]
fn fix_path_for_gui_launch() {
    let current = std::env::var("PATH").unwrap_or_default();
    let home = std::env::var("HOME").unwrap_or_default();
    let has_apple_homebrew = !std::path::Path::new("/opt/homebrew/bin").is_dir()
        || current.contains("/opt/homebrew/bin");
    let has_user_bin = !home.is_empty()
        && (current.contains(&format!("{home}/.local/bin"))
            || current.contains(&format!("{home}/.cargo/bin"))
            || current.contains("/.nvm/")
            || current.contains("/fnm_multishells/"));
    if has_apple_homebrew && has_user_bin {
        return;
    }

    let Some(path) = login_shell_path() else {
        tracing::warn!("fix_path: login shell PATH unavailable, keeping process PATH");
        return;
    };
    tracing::info!(
        "fix_path: PATH inherited from login shell (len={})",
        path.len()
    );
    std::env::set_var("PATH", path);
}

#[cfg(not(unix))]
fn fix_path_for_gui_launch() {}

/// 进程级 CJK locale 兜底 —— **从底层一次性解决**所有"中文乱码"类问题的根因修复。
///
/// macOS 从 Dock/Launchpad/Finder 启动的 GUI app 不继承用户 shell 的 `LANG`/`LC_*`,整个进程
/// 落到 C/POSIX locale。后果遍布全栈:zsh 把中文路径在 `%~` prompt 里转义成 `\M-^F\M-^M…`
/// 乱码;`lsof`/`ps` 输出的中文路径/命令行被转义 → cwd 解析 / agent 识别失败。过去是逐个 spawn
/// 点打补丁(lsof 设了、ps 没设、PTY 没设),散且易漏。这里在 `main()` **最早期、建任何线程前**
/// (`set_var` 此刻单线程安全)一次性把 `LC_CTYPE` 兜成 UTF-8 —— 之后 PTY shell、lsof、ps、git、
/// which 等**所有子进程一律继承**,无需再各自 `.env()`。
///
/// 只设 `LC_CTYPE`(字符分类),**不碰 `LANG`/`LC_MESSAGES`**:乱码只与字符处理有关,不应顺带把
/// 程序消息、原生菜单语言(`MenuLang` 读 `LANG`)强行变英文。值用裸 `UTF-8`(macOS 专有、必然可用),
/// 不臆造 `zh_Hans_CN.UTF-8` 这类可能不存在、`setlocale` 失败反落 C 的 locale。
/// 已有任一 UTF-8 locale(用户从 terminal 启动 / 显式设过)→ 尊重,不动。
#[cfg(target_os = "macos")]
fn fix_locale_for_gui_launch() {
    if !locale_env_has_utf8(&std::collections::HashMap::new(), |k| std::env::var(k).ok()) {
        std::env::set_var("LC_CTYPE", "UTF-8");
        tracing::info!("fix_locale: 进程无 UTF-8 locale,兜底 LC_CTYPE=UTF-8(GUI 启动)");
    }
}

#[cfg(not(target_os = "macos"))]
fn fix_locale_for_gui_launch() {}

/// macOS / Unix GUI 启动期提升进程文件描述符软上限(`RLIMIT_NOFILE`)。
/// macOS 从 Finder / Dock 启动的 GUI 应用默认软上限仅为 256, ~65 个并发 PTY(每 PTY 3 FD)
/// 即会撞上 `EMFILE: Too many open files`。注意 XNU 内核要求 `setrlimit(RLIMIT_NOFILE)` 的
/// `rlim_cur <= OPEN_MAX(10240)`, 即便 `rlim_max == RLIM_INFINITY` 也必须截断到 10240。
#[cfg(unix)]
fn raise_fd_soft_limit() {
    const TARGET_NOFILE: libc::rlim_t = 10_240;
    // SAFETY: getrlimit/setrlimit 为标准 POSIX 系统调用, rlimit 结构体栈上有效初始化。
    unsafe {
        let mut rl = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl) != 0 {
            return;
        }
        for target in [TARGET_NOFILE, 4_096] {
            let cap = if rl.rlim_max == libc::RLIM_INFINITY || rl.rlim_max > target {
                target
            } else {
                rl.rlim_max
            };
            if rl.rlim_cur >= cap {
                break;
            }
            let next = libc::rlimit {
                rlim_cur: cap,
                rlim_max: rl.rlim_max,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &next) == 0 {
                break;
            }
        }
    }
}

#[cfg(not(unix))]
fn raise_fd_soft_limit() {}

// ============================
// main
// ============================
fn main() {
    // 跨任务 CLI 快路径(`vibeterm list / ask / send / read / wait / diff`):
    // 必须在 tracing / audio / single-instance / Tauri GUI 初始化前短路退出,冷启动 ~2ms 且零窗口副作用。
    if let Some(code) = bridge::try_run_cli_from_env_args() {
        std::process::exit(code);
    }

    init_tracing();
    // 提升 RLIMIT_NOFILE 软上限(防 macOS GUI 默认 256 FD 在 65+ 并发任务时 EMFILE 崩溃)。
    raise_fd_soft_limit();
    // CJK 根因兜底:必须最早(建任何线程前 set_var 才安全)。让全进程及所有子进程继承 UTF-8 ctype。
    fix_locale_for_gui_launch();
    // 必须早于任何后台线程(含音频线程)和 which::which / PTY spawn — 单线程期 set_var("PATH") 才安全。
    fix_path_for_gui_launch();
    // 常驻音频线程(通知声音用 rodio 进程内播放,替代反复 fork 的 afplay)。早启动,后续直接 send。
    init_audio_thread();
    // 后台非阻塞同步全局 `vibeterm/SKILL.md`(遵循 config.toml `agent_bridge` 开关,0ms 阻塞首屏)。
    let _ = std::thread::Builder::new()
        .name("skill-sync".into())
        .spawn(|| {
            let enabled = vibeterm_config::Config::load()
                .map(|c| c.agent_bridge)
                .unwrap_or(true);
            skill_sync::sync_global_skills(enabled);
        });
    // Windows Toast 通知依赖 HKCU AUMID DisplayName 展示应用名(dev / 便携启动均受益)。
    #[cfg(target_os = "windows")]
    register_windows_aumid();

    // 创建配置目录(首启动)
    if let Err(e) = vibeterm_config::config_dir() {
        eprintln!("config dir error: {e}");
    }

    let terminals = Arc::new(TerminalRegistry::new());
    let tasks = Arc::new(TaskRegistry::new());
    let status_detectors: bridge::DetectorMap =
        Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let (bridge_handle, bridge_listener) = match bridge::BridgeHandle::bind_local() {
        Ok((h, l)) => (Some(h), Some(l)),
        Err(e) => {
            tracing::warn!(err = %e, "failed to bind local cross-task bridge listener");
            (None, None)
        }
    };
    let bridge_listener_slot = std::sync::Mutex::new(bridge_listener);

    let state = AppState {
        terminals,
        tasks,
        menu_lang: std::sync::Mutex::new(MenuLang::from_env()),
        status_detectors,
        bridge: bridge_handle,
        last_notify: std::sync::Mutex::new(None),
        last_agent_completed: std::sync::Mutex::new(std::collections::HashMap::new()),
        last_persistent_remind: std::sync::Mutex::new(None),
        focused_window: std::sync::Mutex::new(Some("main".into())),
    };

    // 首启动:若无任务则创建一个 Default
    if let Ok(list) = state.tasks.list() {
        if list.is_empty() {
            let name = match std::env::var("LANG")
                .unwrap_or_default()
                .to_lowercase()
                .as_str()
            {
                s if s.starts_with("zh") => "默认".to_string(),
                s if s.starts_with("ja") => "デフォルト".to_string(),
                _ => "Default".to_string(),
            };
            let _ = state.tasks.create(name, None, None);
        }
    }

    tauri::Builder::default()
        // 必须第一个注册: 第二次启动时聚焦已有主窗口而非起平行实例 —— 平行实例会与
        // 当前实例 last-writer-wins 抢 tasks.json, 把用户已删的任务覆盖回来.
        .plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
        }))
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        // 应用内自动更新 + 安装后重启. 🔴 零侵入: 插件只注册能力,实际 check()/install/restart
        // 全部仅在用户于设置·更新页手动点击时由前端调用,无任何启动期或后台自动触发.
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(state)
        .invoke_handler(tauri::generate_handler![
            // Terminal
            write_pty,
            resize_pty,
            close_pty,
            spawn_terminal_in_task,
            detach_terminal,
            terminal_size,
            paste_clipboard,
            write_clipboard_text,
            get_clipboard_images_dir,
            open_clipboard_images_dir,
            clear_clipboard_images,
            // Tasks
            list_tasks,
            create_task,
            resolve_dropped_folder,
            close_task,
            cleanup_done_workers,
            rename_task,
            reorder_tasks,
            set_active_task,
            set_task_split_tree,
            set_task_notify_muted,
            // 通知偏好
            get_notify_prefs,
            save_notify_prefs,
            notify_permission,
            request_notify_permission,
            preview_notify_sound,
            list_builtin_sounds,
            // Git worktree
            git_is_repo,
            git_repo_root,
            git_list_branches,
            git_add_worktree,
            git_remove_worktree,
            // Theme / Config
            get_config,
            open_config_dir,
            set_shell_integration,
            set_agent_bridge,
            set_new_task_position,
            set_max_concurrent_workers,
            set_auto_check_updates,
            set_active_theme,
            list_themes,
            get_theme,
            get_env_file,
            save_env_file,
            get_keybindings,
            get_default_keybindings,
            save_keybindings,
            reset_keybindings,
            detect_agent_for_terminal,
            reset_prompts,
            get_prompts,
            save_prompts,
            // Custom Actions
            get_actions,
            execute_action,
            // layout snapshot
            get_active_task,
            // Window
            open_floating,
            close_floating,
            focus_window,
            invoke_global_action,
            // i18n
            set_menu_lang,
            // AI CLI 检测
            detect_ai_clis,
            // Agent watch (v1..v5) — Claude usage_cache + Claude/Codex/Agy/Grok session
            get_claude_usage_cache,
            get_claude_session,
            get_codex_session,
            get_agy_session,
            get_grok_session,
            // 按 cwd 精确查 session (per-active-terminal 语义)
            get_claude_session_by_cwd,
            get_codex_session_by_cwd,
            get_agy_session_by_cwd,
            get_grok_session_by_cwd,
            get_claude_block_by_cwd,
            get_codex_block_by_cwd,
            get_claude_tokens_today,
            get_claude_plan,
            // v4: cwd + git status (按需调, 非常驻 watcher)
            get_terminal_cwd,
            git_status_brief,
            git_stash_count,
            git_diff,
            gh_pr_status,
            list_layouts,
            agent_resume_command,
            save_scrollback,
            load_scrollback,
            // 状态栏自定义配置
            get_statusline_config,
            save_statusline_config,
            // 打开外部 URL / 文件
            open_external,
        ])
        .setup(move |app| {
            // agent 状态走纯嗅探(OSC 标题 spinner + 输出时序)+ 只读文件监听, 不再装/起任何
            // hook server, 零侵入: 默认不碰 ~/.claude / ~/.codex, 也不会被外部会话污染.

            if let Some(std_listener) = bridge_listener_slot.lock().ok().and_then(|mut g| g.take())
            {
                let st = app.state::<AppState>();
                if let Some(ref br) = st.bridge {
                    let app_for_dirty = app.handle().clone();
                    let tasks_for_dirty = st.tasks.clone();
                    let app_for_spawn = app.handle().clone();
                    let ctx = Arc::new(bridge::BridgeContext {
                        terminals: st.terminals.clone(),
                        tasks: st.tasks.clone(),
                        status_detectors: st.status_detectors.clone(),
                        bridge: br.clone(),
                        app_handle: Some(app.handle().clone()),
                        on_tasks_dirty: Some(Arc::new(move || {
                            emit_tasks_changed(&app_for_dirty, &tasks_for_dirty);
                        })),
                        spawn_task_pty: Some(Arc::new(move |task_id, cwd| {
                            let state = app_for_spawn.state::<AppState>();
                            // 与前端 `spawn_terminal_in_task(task_id, Some(0))` 共享 slot_lock(0) 幂等锁:
                            // 若用户在排队期间已点击侧栏打开了该子任务终端,直接复用已有 PTY,绝不重复派生。
                            let lock = state
                                .tasks
                                .slot_lock(task_id, 0)
                                .map_err(|e| e.to_string())?;
                            let _guard =
                                lock.lock().map_err(|_| "slot_lock poisoned".to_string())?;
                            if let Ok(Some(existing)) = state.tasks.terminal_for_slot(task_id, 0) {
                                if state.terminals.total_bytes(existing).is_ok() {
                                    return Ok(existing);
                                }
                                let _ = state.tasks.unbind_terminal(existing);
                            }
                            let opts = vibeterm_ipc::SpawnPtyOpts {
                                rows: 32,
                                cols: 120,
                                cwd,
                                command: None,
                                args: None,
                                env: None,
                            };
                            let (tid, finished) = crate::spawn_headless_inner(
                                opts,
                                Some(task_id),
                                Some(0),
                                &state,
                                &app_for_spawn,
                            )
                            .map_err(|e| format!("{e:?}"))?;
                            // 记录无头 PTY 的初始 32×120 尺寸到 last_size,确保前端首次切入该任务时
                            // terminal_size() 能检测出与真实视图列宽的差异并触发重排清屏。
                            let _ = state.terminals.resize(tid, 32, 120);
                            if finished.load(std::sync::atomic::Ordering::SeqCst) {
                                crate::reap_exited_terminal(&app_for_spawn, &state, tid);
                                return Err("worker shell exited immediately after spawn".into());
                            }
                            Ok(tid)
                        })),
                    });
                    let ctx_for_monitor = ctx.clone();
                    tauri::async_runtime::spawn(async move {
                        let _monitor = fleet::start_fleet_monitor(ctx_for_monitor);
                        if let Err(e) = bridge::start_bridge_server(std_listener, ctx) {
                            tracing::warn!(err = %e, "start_bridge_server failed");
                        }
                    });
                }
            }

            background::start_background_tasks(&app.handle().clone());

            // 主窗口:平台特异创建 — macOS 用 Overlay titleBar(原生 traffic lights),
            // 其它平台保持 decorations:false 走自渲 titleBar(Win 风格右上三按钮)
            // background_color #111 让原生窗口在 webview 加载前就是暗色,不闪白
            let main_builder =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("VibeTerm")
                    .inner_size(1100.0, 720.0)
                    .min_inner_size(800.0, 500.0)
                    .background_color(tauri::window::Color(0x11, 0x11, 0x11, 0xff));
            // 历史注释提到关 drag-drop handler 是为状态栏 widget 排序; 但 solid-dnd 用
            // pointer events (pointerdown/move/up), 与 HTML5 native DnD 无关. Tauri
            // native drag-drop 必须开 — 否则 WebView 自己处理 drop, 拖图片进终端
            // 会被当成浏览器导航直接打开文件 (terminal/index.tsx 的 onDragDropEvent 监听失效).
            #[cfg(target_os = "macos")]
            let main_builder = main_builder
                .title_bar_style(tauri::TitleBarStyle::Overlay)
                .hidden_title(true)
                // wry PR #1662:transparent(true) 触发 WKWebView drawsBackground=false,
                // 修 resize 时 WebView 渲染滞后露白底的问题(已用 NSWindow.bg #111 兜底显示)
                .transparent(true);
            #[cfg(not(target_os = "macos"))]
            let main_builder = main_builder.decorations(false);
            let main_win = main_builder
                .build()
                .map_err(|e| Box::<dyn std::error::Error>::from(e.to_string()))?;
            #[cfg(target_os = "macos")]
            apply_macos_vibrancy(&main_win);
            #[cfg(target_os = "windows")]
            harden_windows_webview(&main_win);
            #[cfg(not(any(target_os = "macos", target_os = "windows")))]
            let _ = main_win;

            // macOS 完整菜单栏 + 派发到 web
            #[cfg(target_os = "macos")]
            {
                let lang = app
                    .try_state::<AppState>()
                    .map(|s| current_menu_lang(&s))
                    .unwrap_or(MenuLang::En);
                let menu = build_menu(app.handle(), lang)?;
                app.set_menu(menu)?;
                app.on_menu_event(|app_handle, ev| {
                    let id = ev.id().0.clone();
                    tracing::debug!(menu_id = %id, "menu event");
                    match id.as_str() {
                        // 当前聚焦窗口级动作(支持主窗与所有浮窗,不强切主窗前台):
                        // 修复浮窗按 Cmd+W/D/T/F/C/A 被 macOS 菜单栏劫持到主窗口的问题。
                        "edit_copy" | "edit_select_all" | "find_in_terminal" | "new_terminal"
                        | "close_terminal" | "split_horizontal" | "split_vertical" => {
                            let target_label = app_handle
                                .webview_windows()
                                .into_iter()
                                .find(|(_, w)| w.is_focused().unwrap_or(false))
                                .map(|(label, _)| label)
                                .unwrap_or_else(|| "main".into());
                            let _ = app_handle.emit_to(
                                tauri::EventTarget::WebviewWindow {
                                    label: target_label,
                                },
                                "window_action",
                                id,
                            );
                        }
                        "open_config_dir" => {
                            if let Ok(dir) = vibeterm_config::config_dir() {
                                let _ = tauri_plugin_opener::open_path(&dir, None::<&str>);
                            }
                        }
                        "open_github" => open_url_safe(app_handle, GH_REPO_URL),
                        "open_issues" => {
                            open_url_safe(app_handle, &format!("{GH_REPO_URL}/issues"))
                        }
                        "open_privacy" => {
                            open_url_safe(app_handle, &format!("{GH_REPO_URL}#readme"))
                        }
                        "focus_main" => {
                            if let Some(w) = app_handle.get_webview_window("main") {
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                        // 浮窗 focus(id 格式:focus_floating:<label>)
                        id if id.starts_with("focus_floating:") => {
                            let label = &id["focus_floating:".len()..];
                            if let Some(w) = app_handle.get_webview_window(label) {
                                let _ = w.show();
                                let _ = w.set_focus();
                            }
                        }
                        // 其余:转给 main 窗口的 global_action listener
                        _ => {
                            if let Some(main) = app_handle.get_webview_window("main") {
                                let _ = main.show();
                                let _ = main.set_focus();
                                let _ = app_handle.emit_to(
                                    tauri::EventTarget::WebviewWindow {
                                        label: "main".into(),
                                    },
                                    "global_action",
                                    id,
                                );
                            }
                        }
                    }
                });
            }

            Ok(())
        })
        .on_window_event(|window, event| {
            // 窗口焦点变化(主窗与浮窗统一追踪):
            //   - 主窗聚焦/失焦 → 同步 window_focused;聚焦 + NOTIFY_FOCUS_GRACE 内有 last_notify 切 task
            //   - 浮窗 `floating-{id}` 聚焦/失焦 → 同步 focused_floating_task(聚焦时标该 task 已读、压制后台通知与角标)
            if let tauri::WindowEvent::Focused(focused) = event {
                let label = window.label().to_string();
                let app = window.app_handle().clone();
                if let Some(state) = app.try_state::<AppState>() {
                    if let Ok(mut g) = state.focused_window.lock() {
                        if *focused {
                            *g = Some(label.clone());
                        } else if g.as_deref() == Some(label.as_str()) {
                            *g = None;
                        }
                    }
                    if label == "main" {
                        tracing::info!(
                            focused = *focused,
                            "WindowEvent::Focused(主窗口焦点事件触发)"
                        );
                        if *focused {
                            let task = state.last_notify.lock().ok().and_then(|mut g| {
                                g.take().filter(|(_, t)| t.elapsed() < NOTIFY_FOCUS_GRACE)
                            });
                            if let Some((task_id, _)) = task {
                                // 第一时间发 notification_focus_target 让前端在首帧即切到目标任务(主线程零磁盘 I/O;
                                // active_main 持久化交由前端 setActiveTask IPC 的 spawn_blocking 异步落盘)。
                                let _ = app.emit(
                                    "notification_focus_target",
                                    serde_json::json!({"task_id": task_id}),
                                );
                            }
                        }
                        if state.tasks.set_window_focused(*focused).unwrap_or(false) {
                            emit_tasks_changed(&app, &state.tasks);
                            refresh_dock_badge(&app, &state.tasks);
                        }
                    } else if let Some(task_id) = parse_floating_task_id(&label) {
                        let changed = if *focused {
                            state
                                .tasks
                                .set_focused_floating_task(Some(task_id))
                                .unwrap_or(false)
                        } else {
                            state
                                .tasks
                                .clear_focused_floating_task(task_id)
                                .unwrap_or(false)
                        };
                        if changed {
                            emit_tasks_changed(&app, &state.tasks);
                            refresh_dock_badge(&app, &state.tasks);
                        }
                    }
                }
            }
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let label = window.label().to_string();
                if cfg!(target_os = "macos") && label == "main" {
                    // macOS:关主窗 = 隐藏而非真退,符合 Cocoa 惯例
                    tracing::info!("main close intercepted -> hide");
                    api.prevent_close();
                    let _ = window.hide();
                    return;
                }
                if !cfg!(target_os = "macos") && label == "main" {
                    // Windows/Linux:关主窗同时关闭全部浮窗,避免孤儿浮窗滞留阻止进程退出。
                    for (w_label, w) in window.app_handle().webview_windows() {
                        if w_label.starts_with("floating-") {
                            let _ = w.close();
                        }
                    }
                }
            }
            // 浮窗销毁统一收口(系统关闭 / close_floating / close_task 均汇入此单一路径):
            // 清理焦点态、将对应 task 还原为 MainWorkspace、发 floating_closed、重建 macOS 菜单。
            if let tauri::WindowEvent::Destroyed = event {
                let label = window.label().to_string();
                let app = window.app_handle().clone();
                if let Some(state) = app.try_state::<AppState>() {
                    if let Ok(mut g) = state.focused_window.lock() {
                        if g.as_deref() == Some(label.as_str()) {
                            *g = None;
                        }
                    }
                    if let Some(task_id) = parse_floating_task_id(&label) {
                        let _ = state.tasks.clear_focused_floating_task(task_id);
                        if let Ok(Some(dto)) = state.tasks.task_dto(task_id) {
                            if matches!(dto.location, TaskLocation::Floating(ref l) if l == &label)
                            {
                                let _ = state
                                    .tasks
                                    .set_location(task_id, TaskLocation::MainWorkspace);
                            }
                        }
                        emit_tasks_changed(&app, &state.tasks);
                        refresh_dock_badge(&app, &state.tasks);
                        let _ = app.emit("floating_closed", &label);
                        #[cfg(target_os = "macos")]
                        if let Ok(menu) =
                            build_menu_excluding(&app, current_menu_lang(&state), Some(&label))
                        {
                            let _ = app.set_menu(menu);
                        }
                    }
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("error building tauri app")
        .run(|app, event| match event {
            #[cfg(target_os = "macos")]
            RunEvent::ExitRequested { code, api, .. } => {
                if code.is_none() {
                    api.prevent_exit();
                }
            }
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => {
                if let Some(w) = app.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            }
            RunEvent::Exit => {
                // 全平台退出兜底:终止活跃带外验证子进程组并关闭所有存活 PTY 子进程,避免孤儿进程滞留。
                if let Some(state) = app.try_state::<AppState>() {
                    if let Some(ref br) = state.bridge {
                        br.fleet.shutdown_all();
                    }
                    if let Ok(mut map) = state.status_detectors.lock() {
                        map.clear();
                    }
                    state.terminals.close_all();
                }
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 默认 filter 必须能被 EnvFilter 解析(否则 release 启动会 panic)
    #[test]
    fn default_log_filter_parses_cleanly() {
        let f = default_log_filter();
        EnvFilter::new(f);
    }

    /// debug build → info,release build → warn。
    /// `cargo test` 默认以 debug profile 编译,故此处必为 "info"。
    #[test]
    fn default_log_filter_is_info_in_debug_build() {
        assert_eq!(default_log_filter(), "info");
    }

    #[cfg(unix)]
    #[test]
    fn raise_fd_soft_limit_lifts_nofile_above_gui_256_cap() {
        raise_fd_soft_limit();
        unsafe {
            let mut rl = libc::rlimit {
                rlim_cur: 0,
                rlim_max: 0,
            };
            assert_eq!(libc::getrlimit(libc::RLIMIT_NOFILE, &mut rl), 0);
            let expected_min = if rl.rlim_max == libc::RLIM_INFINITY || rl.rlim_max >= 1024 {
                1024
            } else {
                rl.rlim_max
            };
            assert!(
                rl.rlim_cur >= expected_min,
                "expected rlim_cur >= {expected_min}, got cur={} max={}",
                rl.rlim_cur,
                rl.rlim_max
            );
        }
    }
}
