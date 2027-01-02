//! Terminal/PTY IPC:spawn 链(含 LazyChannelSink 嗅探 sink 与统一收口 reap)、
//! G5 scrollback 快照、剪贴板粘贴、终端 cwd 诊断。从 main.rs 拆出(行为不变)。

use std::sync::Arc;

use tauri::ipc::Channel;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_clipboard_manager::ClipboardExt;
use vibeterm_config::{Config, EnvFile};
use vibeterm_core::TaskRegistry;
use vibeterm_ipc::{IpcError, IpcResult, SpawnPtyOpts, SpawnPtyResult, TerminalId};
use vibeterm_pty::{ChunkSink, ExitInfo, SpawnOpts};
use vibeterm_status::StatusDetector;

use crate::clipboard_files;
use crate::{
    emit_tasks_changed, expand_and_validate_cwd, map_task_err, notify_status_transition,
    refresh_dock_badge, require_main_window, require_task_access, require_terminal_access,
    AppState,
};

// ============================
// IPC commands — Terminal
// ============================

struct PassThroughSink {
    channel: Channel<Vec<u8>>,
}

impl vibeterm_pty::ChunkSink for PassThroughSink {
    fn push(&self, chunk: Vec<u8>) {
        let _ = self.channel.send(chunk);
    }
    fn finish(&self, _info: vibeterm_pty::ExitInfo) {}
}

// 在指定 task 下 spawn(可选 slot_id 做幂等)
#[tauri::command]
pub(crate) async fn spawn_terminal_in_task(
    task_id: vibeterm_ipc::TaskId,
    slot_id: Option<u32>,
    opts: SpawnPtyOpts,
    channel: Channel<Vec<u8>>,
    window: tauri::WebviewWindow,
    _state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<SpawnPtyResult> {
    require_task_access(&window, task_id)?;
    // slot_lock / PTY spawn / zdotdir 落盘 / EnvFile::load 均可能阻塞,移到 blocking 池
    tokio::task::spawn_blocking(move || {
        let state = app.state::<AppState>();
        // (task, slot) 幂等 — 用 slot_lock 序列化"查 + spawn + bind",避免并发 race。
        // 没 slot_id 走无幂等直接 spawn 路径。
        let Some(sid) = slot_id else {
            return spawn_and_attach_channel(opts, channel, Some(task_id), None, &state, &app);
        };

        let lock = state.tasks.slot_lock(task_id, sid).map_err(map_task_err)?;
        let _guard = lock.lock().map_err(|_| IpcError::Unknown {
            trace_id: "slot_lock poisoned".into(),
        })?;

        // 临界区:lock 拿到后,先查;还没绑 → spawn 后写回;已绑 → attach 共享 PTY。
        // 若已绑终端刚退出被回收(NotFound)→ 清理陈旧 slot 映射后落入全新重建。
        if let Ok(Some(existing)) = state.tasks.terminal_for_slot(task_id, sid) {
            match state.terminals.attach_sink(
                existing,
                PassThroughSink {
                    channel: channel.clone(),
                },
            ) {
                Ok(sink_id) => {
                    // sink_id 回传给前端:组件卸载(浮窗关闭 / LRU 虚拟化淘汰)时 detach,
                    // 避免给共享 PTY 残留死 WebView sink。
                    return Ok(SpawnPtyResult {
                        terminal_id: existing,
                        sink_id: Some(sink_id),
                        created: false,
                    });
                }
                Err(vibeterm_core::TerminalRegistryError::NotFound(_)) => {
                    tracing::debug!(
                        task_id,
                        slot_id = sid,
                        stale_terminal_id = existing,
                        "stale slot binding detected, unbinding and respawning"
                    );
                    let _ = state.tasks.unbind_terminal(existing);
                }
                Err(e) => {
                    return Err(IpcError::PtySpawnFailed {
                        reason: e.to_string(),
                    });
                }
            }
        }

        spawn_and_attach_channel(opts, channel, Some(task_id), Some(sid), &state, &app)
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("spawn_terminal_in_task:join:{e}"),
    })?
}

/// command(shell 路径)的 basename 是否为 zsh。
pub(crate) fn is_zsh(command: &str) -> bool {
    std::path::Path::new(command)
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "zsh")
}

/// command(shell 路径)的 basename 是否为 PowerShell(`pwsh` / `pwsh.exe` / `powershell` / `powershell.exe`)。
#[cfg(any(target_os = "windows", test))]
pub(crate) fn is_powershell(command: &str) -> bool {
    let base = command.rsplit(['/', '\\']).next().unwrap_or(command);
    let lower = base.to_ascii_lowercase();
    let stem = lower.strip_suffix(".exe").unwrap_or(&lower);
    matches!(stem, "pwsh" | "powershell")
}

#[cfg(any(target_os = "windows", test))]
const PWSH_INIT_SCRIPT: &str = include_str!("shell-hooks/pwsh/init.ps1");

/// 确保 PowerShell 零侵入集成脚本落盘(`config_dir/shell-integration/pwsh/init.ps1`)。
/// 每次返回缓存前复核路径匹配当前 config_dir 且文件仍存在,防止目录被外部删除或重定向后失效。
#[cfg(target_os = "windows")]
pub(crate) fn ensure_pwsh_hook_script() -> Option<std::path::PathBuf> {
    static SCRIPT: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);
    let expected = vibeterm_config::config_dir()
        .ok()?
        .join("shell-integration")
        .join("pwsh")
        .join("init.ps1");
    let mut guard = SCRIPT.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(path) = guard.as_ref() {
        if path == &expected && path.is_file() {
            return Some(path.clone());
        }
    }
    if let Some(parent) = expected.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            tracing::warn!(err = %e, path = %parent.display(), "create pwsh hook dir failed");
            return None;
        }
    }
    if std::fs::read(&expected).ok().as_deref() != Some(PWSH_INIT_SCRIPT.as_bytes()) {
        if let Err(e) = vibeterm_config::atomic_write(&expected, PWSH_INIT_SCRIPT.as_bytes()) {
            tracing::warn!(err = %e, path = %expected.display(), "write pwsh init.ps1 failed");
            return None;
        }
    }
    *guard = Some(expected.clone());
    Some(expected)
}

/// 构造 PowerShell 零侵入瞬态加载参数:不带 `-NoProfile`(保留用户 `$PROFILE` 优先加载),
/// 通过 `-NoExit -ExecutionPolicy Bypass -Command` 加载 VibeTerm 自己的 `init.ps1`。
#[cfg(any(target_os = "windows", test))]
pub(crate) fn pwsh_init_args(script_path: &std::path::Path) -> Vec<String> {
    let clean = vibeterm_config::strip_verbatim_drive(&script_path.to_string_lossy());
    let mut escaped = String::with_capacity(clean.len());
    for ch in clean.chars() {
        match ch {
            '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' => {
                escaped.push(ch);
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    vec![
        "-NoExit".into(),
        "-ExecutionPolicy".into(),
        "Bypass".into(),
        "-Command".into(),
        format!("& {{ try {{ . '{escaped}' }} catch {{}} }}"),
    ]
}

/// 读 config.toml 的 shell_integration 开关(默认 true)。每次 spawn 读一次,
/// 设置改动下次开终端即生效,无需重启。
pub(crate) fn shell_integration_enabled() -> bool {
    Config::load().map(|c| c.shell_integration).unwrap_or(true)
}

/// 确保 zsh 集成的 ZDOTDIR 目录存在(config_dir/shell-integration/zsh),写入 4 个
/// wrapper 文件。app 自有目录,非用户 dotfiles。
/// 每次返回缓存前复核目录匹配当前 config_dir 且 `.zshrc` 仍存在,防止目录被外部删空或配置目录变更后失效。
pub(crate) fn ensure_zsh_zdotdir() -> Option<std::path::PathBuf> {
    static DIR: std::sync::Mutex<Option<std::path::PathBuf>> = std::sync::Mutex::new(None);
    let expected_dir = vibeterm_config::config_dir()
        .ok()?
        .join("shell-integration")
        .join("zsh");
    let mut guard = DIR.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(dir) = guard.as_ref() {
        if dir == &expected_dir && dir.join(".zshrc").is_file() {
            return Some(dir.clone());
        }
    }
    let dir = expected_dir;
    if let Err(e) = std::fs::create_dir_all(&dir) {
        tracing::warn!(err = %e, path = %dir.display(), "create zsh zdotdir failed");
        return None;
    }
    let files = [
        (".zshenv", include_str!("shell-hooks/zdotdir/zshenv")),
        (".zprofile", include_str!("shell-hooks/zdotdir/zprofile")),
        (".zshrc", include_str!("shell-hooks/zdotdir/zshrc")),
        (".zlogin", include_str!("shell-hooks/zdotdir/zlogin")),
    ];
    for (name, content) in files {
        let target = dir.join(name);
        if std::fs::read(&target).ok().as_deref() == Some(content.as_bytes()) {
            continue;
        }
        if let Err(e) = vibeterm_config::atomic_write(&target, content.as_bytes()) {
            tracing::warn!(err = %e, file = name, "write zsh zdotdir wrapper failed");
            return None;
        }
    }
    *guard = Some(dir.clone());
    Some(dir)
}

fn is_valid_env_pair(k: &str, v: &str) -> bool {
    !k.is_empty() && !k.contains('=') && !k.contains('\0') && !v.contains('\0')
}

/// 平台感知的环境变量写入:Windows 下环境变量名大小写不敏感,插入前先清同字母异大小写旧键。
fn env_insert(map: &mut std::collections::HashMap<String, String>, k: String, v: String) {
    #[cfg(target_os = "windows")]
    map.retain(|ek, _| !ek.eq_ignore_ascii_case(&k));
    map.insert(k, v);
}

fn env_insert_if_absent(map: &mut std::collections::HashMap<String, String>, k: &str, v: &str) {
    #[cfg(target_os = "windows")]
    if map.keys().any(|ek| ek.eq_ignore_ascii_case(k)) {
        return;
    }
    #[cfg(not(target_os = "windows"))]
    if map.contains_key(k) {
        return;
    }
    map.insert(k.to_string(), v.to_string());
}

pub(crate) fn resolve_server_shell() -> String {
    #[cfg(target_os = "windows")]
    {
        // Windows 忽略 POSIX $SHELL(Git Bash/MSYS 等可能污染),优先解析完整绝对路径,
        // 避免 bare "pwsh.exe" 受 cwd 劫持或 PATH 解析歧义影响。
        for name in ["pwsh.exe", "powershell.exe", "cmd.exe"] {
            if let Ok(path) = which::which(name) {
                return vibeterm_config::strip_verbatim_drive(&path.to_string_lossy());
            }
        }
        if let Ok(comspec) = std::env::var("ComSpec") {
            let trimmed = comspec.trim();
            if !trimmed.is_empty() {
                return vibeterm_config::strip_verbatim_drive(trimmed);
            }
        }
        r"C:\Windows\System32\cmd.exe".to_string()
    }
    #[cfg(not(target_os = "windows"))]
    {
        std::env::var("SHELL")
            .ok()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default_shell().into())
    }
}

/// 子环境的 locale 类别(`LC_ALL`/`LC_CTYPE`/`LANG`)是否任一为 UTF-8。
/// `overrides`(env.toml / 内联,优先)缺则走 `inherit`(进程继承)。纯函数便于测,
/// 进程级 [`fix_locale_for_gui_launch`] 复用它判断"是否已有 UTF-8 locale 无需兜"。
#[cfg(any(target_os = "macos", test))]
pub(crate) fn locale_env_has_utf8(
    overrides: &std::collections::HashMap<String, String>,
    inherit: impl Fn(&str) -> Option<String>,
) -> bool {
    ["LC_ALL", "LC_CTYPE", "LANG"].iter().any(|k| {
        overrides
            .get(*k)
            .cloned()
            .or_else(|| inherit(k))
            .map(|v| {
                let v = v.to_ascii_lowercase();
                v.contains("utf-8") || v.contains("utf8")
            })
            .unwrap_or(false)
    })
}

fn spawn_and_attach_channel(
    opts: SpawnPtyOpts,
    channel: Channel<Vec<u8>>,
    task_id: Option<vibeterm_ipc::TaskId>,
    slot_id: Option<u32>,
    state: &AppState,
    app: &AppHandle,
) -> IpcResult<SpawnPtyResult> {
    let (id, finished) = spawn_headless_inner(opts, task_id, slot_id, state, app)?;
    let sink_id = state
        .terminals
        .attach_sink(id, PassThroughSink { channel })
        .ok();
    // 极速退出竞态:命令 fork 成功但瞬间退出(如 exec 失败 127)时,读线程的 finish 可能
    // 跑在 id 回填之前;在 attach_sink 回放完残余输出后再补做收口。
    if finished.load(std::sync::atomic::Ordering::SeqCst) {
        reap_exited_terminal(app, state, id);
    }
    Ok(SpawnPtyResult {
        terminal_id: id,
        sink_id,
        created: true,
    })
}

/// 纯 Rust 无头创建 PTY 并挂载原生 `HeadlessStatusSink`(无需 WebView `Channel` 即可运行与状态嗅探,
/// 同时供前端按需挂载/LRU 虚拟化回放与后续后台 Worker 派生复用)。
pub(crate) fn spawn_headless_inner(
    opts: SpawnPtyOpts,
    task_id: Option<vibeterm_ipc::TaskId>,
    slot_id: Option<u32>,
    state: &AppState,
    app: &AppHandle,
) -> IpcResult<(TerminalId, Arc<std::sync::atomic::AtomicBool>)> {
    // 安全门:始终由服务端解析 shell 与 env.toml,忽略客户端传入的 command / args / env,
    // 防止被攻陷的 WebView 借 PTY spawn 任意执行命令或注入危险环境变量。
    let _ = (&opts.command, &opts.args, &opts.env);

    // cwd 优先级:opts.cwd > task.cwd > home_dir(跨平台,Windows 无 $HOME)。
    // 不变式:挂了 worktree 的 task,task.cwd 始终 = worktree_path
    //   (见 vibeterm-core::tasks::create / attach_worktree),所以本路径自动用对。
    let cwd_raw = opts
        .cwd
        .or_else(|| task_id.and_then(|t| state.tasks.cwd(t).ok().flatten()))
        .unwrap_or_else(|| {
            dirs::home_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_else(|| ".".into())
        });
    // 用户可能填 `~/projects/foo` 或 `$HOME/x` — shell 展开 ~ 但 posix_spawn 不会,
    // 这里手工展开;展开后路径不存在 fallback home,避免 PTY 静默 chdir 失败 → 进程 cwd。
    let cwd = expand_and_validate_cwd(&cwd_raw);
    let command = resolve_server_shell();
    #[cfg(target_os = "windows")]
    let mut args: Vec<String> = Vec::new();
    #[cfg(not(target_os = "windows"))]
    let args: Vec<String> = Vec::new();

    // env 合并:进程继承(portable-pty)+ env.toml 全局(Windows 下 key 大小写不敏感覆盖)。
    let mut merged: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    if let Ok(envfile) = EnvFile::load() {
        for (k, v) in envfile.to_env_pairs() {
            env_insert(&mut merged, k, v);
        }
    }
    // 默认 TERM / COLORTERM / TERM_PROGRAM(后者让 shell integration hook 识别)
    env_insert_if_absent(&mut merged, "TERM", "xterm-256color");
    env_insert_if_absent(&mut merged, "COLORTERM", "truecolor");
    env_insert_if_absent(&mut merged, "TERM_PROGRAM", "vibeterm");
    env_insert_if_absent(
        &mut merged,
        "TERM_PROGRAM_VERSION",
        env!("CARGO_PKG_VERSION"),
    );

    // 跨任务 AI 桥接与军团控制面运行态凭据(默认开,config.toml `agent_bridge` 可关):
    // 命令能力发现由 `skill_sync` 托管的全局 `vibeterm/SKILL.md` 提供;此处仅注入本机回环连接凭据、
    // 当前任务身份与内置 `vibeterm` 包装器 PATH,不再向子进程 env 塞长文本协议提示。
    if crate::agent_bridge_enabled() {
        if let Some(ref br) = state.bridge {
            env_insert(
                &mut merged,
                "VIBETERM_BRIDGE_ADDR".into(),
                br.addr().to_string(),
            );
            env_insert(
                &mut merged,
                "VIBETERM_BRIDGE_TOKEN".into(),
                br.token_for_scope(task_id, slot_id),
            );
            if let Some(tid) = task_id {
                env_insert(&mut merged, "VIBETERM_TASK_ID".into(), tid.to_string());
                if let Ok(Some(dto)) = state.tasks.task_dto(tid) {
                    env_insert(&mut merged, "VIBETERM_TASK_NAME".into(), dto.name);
                    if let Some(pid) = dto.parent_task_id {
                        env_insert(
                            &mut merged,
                            "VIBETERM_PARENT_TASK_ID".into(),
                            pid.to_string(),
                        );
                        env_insert(
                            &mut merged,
                            "VIBETERM_PORT_OFFSET".into(),
                            (100 + (tid % 500)).to_string(),
                        );
                    }
                }
            }
            if let Some(sid) = slot_id {
                env_insert(&mut merged, "VIBETERM_SLOT_ID".into(), sid.to_string());
            }
            if let Some(bin_dir) = br.bin_dir() {
                let bin_str = bin_dir.to_string_lossy().into_owned();
                env_insert(&mut merged, "VIBETERM_BIN_DIR".into(), bin_str.clone());
                let sep = if cfg!(windows) { ";" } else { ":" };
                let base_path = merged
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case("PATH"))
                    .map(|(_, v)| v.clone())
                    .or_else(|| std::env::var("PATH").ok())
                    .unwrap_or_default();
                let new_path = if base_path.is_empty() {
                    bin_str
                } else {
                    format!("{bin_str}{sep}{base_path}")
                };
                env_insert(&mut merged, "PATH".into(), new_path);
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        // Windows Python CLI(如 aider / pytest 等)在非 UTF-8 OEM 代码页下易触发编码异常或乱码。
        env_insert_if_absent(&mut merged, "PYTHONUTF8", "1");
        env_insert_if_absent(&mut merged, "PYTHONIOENCODING", "utf-8");
        // PowerShell 零侵入集成(默认开,config 可关):不写用户 $PROFILE,启动时先执行用户 $PROFILE
        // 再瞬态加载 VibeTerm 自己的 init.ps1(设 UTF-8 + OSC 133/9;9/7)。
        if args.is_empty() && is_powershell(&command) && shell_integration_enabled() {
            if let Some(script) = ensure_pwsh_hook_script() {
                args = pwsh_init_args(&script);
            }
        }
    }
    // CJK locale 不在这里逐 spawn 兜:进程级 `fix_locale_for_gui_launch()`(main 最早期)已把
    // LC_CTYPE 兜成 UTF-8,PTY shell 连同 lsof/ps/git 等所有子进程一律继承。env.toml 仍可覆盖。

    // shell 集成自动注入(默认开,config 可关):为 zsh 设临时 ZDOTDIR,让现成的
    // OSC 133 parser 拿到 shell 权威的 prompt/command/exit-code 标记。VS Code/Ghostty
    // 式 ephemeral 注入 —— 只设临时 env + 写 app 自有目录的 wrapper,绝不碰用户 dotfiles。
    if is_zsh(&command) && shell_integration_enabled() {
        if let Some(dir) = ensure_zsh_zdotdir() {
            // 记录用户是否原本设置了 ZDOTDIR;未设时由 wrapper 在启动末 unset ZDOTDIR,
            // 不伪造字面 "~" 也不把注入 ZDOTDIR 泄漏给子进程。
            let explicit_zdotdir = merged
                .get("ZDOTDIR")
                .cloned()
                .or_else(|| std::env::var("ZDOTDIR").ok())
                .filter(|s| !s.is_empty());
            let had_zdotdir = explicit_zdotdir.is_some();
            let user_zdotdir = explicit_zdotdir.or_else(|| {
                std::env::var("HOME")
                    .ok()
                    .filter(|s| !s.is_empty())
                    .or_else(|| dirs::home_dir().map(|p| p.to_string_lossy().into_owned()))
            });
            if let Some(user_dir) = user_zdotdir {
                merged.insert("VIBETERM_USER_ZDOTDIR".into(), user_dir);
            } else {
                merged.remove("VIBETERM_USER_ZDOTDIR");
            }
            if had_zdotdir {
                merged.insert("VIBETERM_HAD_ZDOTDIR".into(), "1".into());
            } else {
                merged.remove("VIBETERM_HAD_ZDOTDIR");
            }
            merged.insert("VIBETERM_INJECTION".into(), "1".into());
            merged.insert("ZDOTDIR".into(), dir.to_string_lossy().into_owned());
        }
    }

    let env: Vec<(String, String)> = merged
        .into_iter()
        .filter(|(k, v)| {
            if is_valid_env_pair(k, v) {
                true
            } else {
                tracing::warn!(key = %k, "dropping invalid env pair before PTY spawn");
                false
            }
        })
        .collect();

    // sink 在 spawn 前构造但需要 terminal_id(spawn 内部才分配)——sink 持
    // Mutex<Option<TerminalId>>,spawn 返回后回填;读线程 push/finish 对 None 容忍。
    let term_id_holder: Arc<std::sync::Mutex<Option<TerminalId>>> =
        Arc::new(std::sync::Mutex::new(None));
    let mut detector = StatusDetector::new(&command);
    detector.set_waiting_confirm_ms(vibeterm_status::DEFAULT_WAITING_CONFIRM_MS);
    let status = Arc::new(std::sync::Mutex::new(detector));
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let sink = HeadlessStatusSink {
        terminal_id_holder: term_id_holder.clone(),
        status: status.clone(),
        tasks: state.tasks.clone(),
        app: app.clone(),
        finished: finished.clone(),
        last_effort: std::sync::Mutex::new(None),
    };
    let id = state
        .terminals
        .spawn(
            SpawnOpts {
                rows: opts.rows,
                cols: opts.cols,
                cwd,
                command,
                args,
                env,
            },
            sink,
        )
        .map_err(|e| IpcError::PtySpawnFailed {
            reason: e.to_string(),
        })?;
    *term_id_holder.lock().unwrap_or_else(|p| p.into_inner()) = Some(id);

    // 注册 status detector 到 AppState. 全局 status-tick 任务(见 setup)周期 tick
    // 这里所有 detector 做 stall/idle 时间态判定; close / PTY 退出时摘除条目.
    if let Ok(mut map) = state.status_detectors.lock() {
        map.insert(id, status.clone());
    }

    if let Some(task_id) = task_id {
        if let Err(e) = state.tasks.attach_terminal(task_id, id) {
            // 绑定失败(典型:task 在 spawn 期间被并发 close)→ 回滚刚起的 PTY,
            // 否则 shell 进程/detector/registry 条目成为无人回收的孤儿。
            tracing::warn!(err = %e, task_id = %task_id, terminal_id = id, "attach_terminal failed, rolling back spawn");
            reap_exited_terminal(app, state, id);
            return Err(IpcError::NotFound {
                resource: "task".into(),
                id: task_id.to_string(),
            });
        }
        // 在检查极速退出与 reap 之前绑定 slot:若下方 finished==true,reap_exited_terminal 会连同
        // slot 映射一并 unbind,杜绝"先 reap 后把死 terminal 绑进 slot"的竞态。
        if let Some(sid) = slot_id {
            if let Err(e) = state.tasks.bind_slot(task_id, sid, id) {
                tracing::warn!(err = %e, task_id = %task_id, slot = %sid, terminal_id = id, "bind_slot failed");
            }
        }
        emit_tasks_changed(app, &state.tasks);
    }
    Ok((id, finished))
}

// ============================================================
// G5: 会话 scrollback 快照(best-effort 恢复)
// ============================================================
// 🟢 零侵入:序列化的终端缓冲按 "taskId:slotId" 键落 VibeTerm 自己的 scrollback.json。
// 重启后前端为每个 task/slot 重建终端时回放旧缓冲(纯展示;旧 shell 进程已不在)。
// 布局/cwd 本就由 tasks.json 持久化,这里只补"看得见的历史"。

/// 单条 scrollback:键 "taskId:slotId" + 序列化缓冲(SerializeAddon 输出)。
#[derive(serde::Deserialize, specta::Type)]
pub(crate) struct ScrollbackEntry {
    key: String,
    data: String,
}

/// 每条 scrollback 上限 ~256KB(char 边界安全截尾),防 scrollback.json 膨胀。
pub(crate) const SCROLLBACK_MAX_BYTES: usize = 256 * 1024;
/// 单次快照最多保存 256 条终端记录,防异常前端 payload 撑爆磁盘。
const SCROLLBACK_MAX_ENTRIES: usize = 256;

/// 保存全部终端的 scrollback(覆盖式原子写)。前端定期 + pagehide 时调用。
#[tauri::command]
pub(crate) async fn save_scrollback(
    entries: Vec<ScrollbackEntry>,
    window: tauri::WebviewWindow,
) -> IpcResult<()> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || {
        let path = match vibeterm_config::scrollback_json_path() {
            Ok(p) => p,
            Err(e) => {
                tracing::warn!(err = %e, "scrollback_json_path failed");
                return;
            }
        };
        let map: std::collections::HashMap<String, String> = entries
            .into_iter()
            .take(SCROLLBACK_MAX_ENTRIES)
            .map(|e| {
                let data = if e.data.len() > SCROLLBACK_MAX_BYTES {
                    // 保留尾部(最近内容)。向 0 方向找 char 边界:即使尾段非法 UTF-8,
                    // 最坏回退到 start=0,绝不越过 len 而 panic(0 永远是边界)。
                    let mut start = e.data.len() - SCROLLBACK_MAX_BYTES;
                    while start > 0 && !e.data.is_char_boundary(start) {
                        start -= 1;
                    }
                    e.data[start..].to_string()
                } else {
                    e.data
                };
                (e.key, data)
            })
            .collect();
        let json = match serde_json::to_vec(&map) {
            Ok(bytes) => bytes,
            Err(e) => {
                tracing::warn!(err = %e, "scrollback serialize failed");
                return;
            }
        };
        if let Err(e) = vibeterm_config::atomic_write(&path, &json) {
            tracing::warn!(err = %e, path = %path.display(), "scrollback atomic_write failed");
        }
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("save_scrollback:join:{e}"),
    })?;
    Ok(())
}

/// 启动时读 scrollback 快照(键 "taskId:slotId" → 序列化缓冲)。缺失 → 空 map。
#[tauri::command]
pub(crate) async fn load_scrollback(
    window: tauri::WebviewWindow,
) -> IpcResult<std::collections::HashMap<String, String>> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| {
        let path = match vibeterm_config::scrollback_json_path() {
            Ok(p) => p,
            Err(_) => return std::collections::HashMap::new(),
        };
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("load_scrollback:join:{e}"),
    })
}

struct StatusTransitionEvent {
    task_id: vibeterm_ipc::TaskId,
    term_id: TerminalId,
    terminal_status: vibeterm_ipc::TaskStatus,
    prev_agg: vibeterm_ipc::TaskStatus,
    new_agg: vibeterm_ipc::TaskStatus,
    by_osc: bool,
}

enum SinkEvent {
    Notify {
        app: AppHandle,
        tasks: Arc<TaskRegistry>,
        transition: Option<StatusTransitionEvent>,
        tasks_dirty: bool,
    },
    Reap {
        app: AppHandle,
        term_id: TerminalId,
        exit_code: Option<i32>,
    },
}

/// 全局单 worker 异步派发器:把 `LazyChannelSink::push` / `finish` 中的通知、角标、
/// `emit_tasks_changed`、以及退出收口全部解耦出 `Terminal::sinks` 锁,
/// 避免持 sinks 锁阻塞 PTY 读线程或与其他锁形成锁序环。
fn sink_event_tx() -> &'static tokio::sync::mpsc::UnboundedSender<SinkEvent> {
    static TX: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<SinkEvent>> =
        std::sync::OnceLock::new();
    TX.get_or_init(|| {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<SinkEvent>();
        tauri::async_runtime::spawn(async move {
            while let Some(ev) = rx.recv().await {
                match ev {
                    SinkEvent::Notify {
                        app,
                        tasks,
                        transition,
                        tasks_dirty,
                    } => {
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Some(tr) = transition {
                                let _ = app.emit(
                                    "task_status_changed",
                                    serde_json::json!({
                                        "task_id": tr.task_id,
                                        "status": tr.terminal_status,
                                    }),
                                );
                                notify_status_transition(
                                    &app,
                                    &tasks,
                                    tr.task_id,
                                    tr.term_id,
                                    tr.prev_agg,
                                    tr.new_agg,
                                    tr.by_osc,
                                );
                                refresh_dock_badge(&app, &tasks);
                            }
                            if tasks_dirty {
                                crate::emit_tasks_changed_coalesced(&app);
                            }
                        })
                        .await;
                    }
                    SinkEvent::Reap {
                        app,
                        term_id,
                        exit_code,
                    } => {
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = app.emit(
                                "terminal_exited",
                                serde_json::json!({
                                    "terminal_id": term_id,
                                    "exit_code": exit_code,
                                }),
                            );
                            if let Some(state) = app.try_state::<AppState>() {
                                reap_exited_terminal(&app, &state, term_id);
                            }
                        })
                        .await;
                    }
                }
            }
        });
        tx
    })
}

pub(crate) struct HeadlessStatusSink {
    terminal_id_holder: Arc<std::sync::Mutex<Option<TerminalId>>>,
    status: Arc<std::sync::Mutex<StatusDetector>>,
    tasks: Arc<TaskRegistry>,
    app: AppHandle,
    /// finish 已执行(PTY 已退出)。spawn 调用方在回填 terminal_id 后检查它补做收口。
    finished: Arc<std::sync::atomic::AtomicBool>,
    /// 上次已提交到 TaskRegistry 的 effort,避免每帧 chunk 重复查锁。
    last_effort: std::sync::Mutex<Option<String>>,
}

/// 终端退出后的统一收口(与 close_pty 同语义):解除 task 关联 + slot 绑定、摘 detector、
/// 从 registry 移除(释放 PTY fd)。供三条此前各漏一截的路径共用:
///   1. PTY 自然退出(finish → 异步 worker,否则 ghost Running 蓝灯永挂 + slot 指向死 PTY);
///   2. spawn_inner 回滚(attach 到已关闭的 task → 孤儿 PTY);
///   3. spawn_inner 极速退出补收(finish 先于 id 回填)。
///
/// ⚠️ 不得在 PTY 读线程的 sinks 锁内直接调用(terminals.close 取 registry 锁,
/// 必须经独立 worker)。
pub(crate) fn reap_exited_terminal(app: &AppHandle, state: &AppState, id: TerminalId) {
    let _ = state.tasks.detach_terminal(id);
    let _ = state.tasks.unbind_terminal(id);
    if let Ok(mut map) = state.status_detectors.lock() {
        map.remove(&id);
    }
    let _ = state.terminals.close(id);
    emit_tasks_changed(app, &state.tasks);
    refresh_dock_badge(app, &state.tasks);
}

impl ChunkSink for HeadlessStatusSink {
    fn push(&self, chunk: Vec<u8>) {
        let id_opt = *self
            .terminal_id_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        // 一次锁取 (new_status, idle_by_osc, epoch, effort):
        // epoch 由 StatusDetector 每次状态跃迁单调递增,供 TaskRegistry 拒绝乱序旧回写。
        let (new_status, idle_by_osc, epoch, sniffed_effort) = {
            let mut d = self.status.lock().unwrap_or_else(|p| p.into_inner());
            let s = d.feed(&chunk);
            (
                s,
                d.idle_by_osc(),
                d.epoch(),
                d.last_effort().map(|x| x.to_string()),
            )
        };
        // 状态 / effort 变更只更新轻量内存态,阻塞的通知 / 角标 / emit_tasks_changed
        // 全部经异步通道解耦出 sinks 锁。
        let mut transition = None;
        let mut tasks_dirty = false;
        if let (Some(id), Some(s)) = (id_opt, new_status) {
            if let Ok(Some((task_id, prev_agg, new_agg))) = self
                .tasks
                .update_terminal_status_with_epoch(id, s, idle_by_osc, epoch)
            {
                transition = Some(StatusTransitionEvent {
                    task_id,
                    term_id: id,
                    terminal_status: s,
                    prev_agg,
                    new_agg,
                    by_osc: idle_by_osc,
                });
                tasks_dirty = true;
            }
        }
        // effort: 嗅探到 "thinking with X effort" → 仅在值真变时写 task.effort。
        if let (Some(id), Some(eff)) = (id_opt, sniffed_effort) {
            let effort_changed = {
                let mut prev = self.last_effort.lock().unwrap_or_else(|p| p.into_inner());
                if prev.as_deref() != Some(eff.as_str()) {
                    *prev = Some(eff.clone());
                    true
                } else {
                    false
                }
            };
            if effort_changed {
                if let Ok(Some(_)) = self.tasks.set_effort_for_terminal(id, Some(eff)) {
                    tasks_dirty = true;
                }
            }
        }
        if transition.is_some() || tasks_dirty {
            let _ = sink_event_tx().send(SinkEvent::Notify {
                app: self.app.clone(),
                tasks: self.tasks.clone(),
                transition,
                tasks_dirty,
            });
        }
    }
    fn finish(&self, info: ExitInfo) {
        // 先置标志:spawn_inner 回填 id 后据此补收口(极速退出竞态)。
        self.finished
            .store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(id) = *self
            .terminal_id_holder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
        {
            // 立即摘 detector(廉价,让 200ms tick 马上停);其余收口(emit/detach/unbind/close)
            // 统一派发给异步 worker,不在 sinks 锁内阻塞或取 registry 锁。
            if let Some(state) = self.app.try_state::<AppState>() {
                if let Ok(mut map) = state.status_detectors.lock() {
                    map.remove(&id);
                }
            }
            tracing::info!(?info, terminal_id = id, "pty exited");
            let _ = sink_event_tx().send(SinkEvent::Reap {
                app: self.app.clone(),
                term_id: id,
                exit_code: info.exit_code,
            });
        }
    }
}

#[tauri::command]
pub(crate) async fn write_pty(
    id: TerminalId,
    data: Vec<u8>,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<()> {
    require_terminal_access(&window, &state, id)?;
    // 标记"用户在动" — Stalled 检测要求 last_user_input > last_chunk_at,
    // 排除 agent 跑完任务停在 prompt 长期空闲被误判为卡住的场景.
    // 过滤终端协议自动回报(Focus In/Out、鼠标事件、CPR/DA/DECRPM/配色回复),避免点击切入任务
    // 或滚动时误清 WaitingInput 或污染跨任务未提交草稿态。
    if !data.is_empty() {
        let input_kind = vibeterm_status::classify_pty_input(&data);
        if input_kind != vibeterm_status::PtyInputKind::TerminalReport {
            if let Some(ref br) = state.bridge {
                br.record_user_input(&state.tasks, id, &data);
            }
            let mut tasks_dirty = false;
            if input_kind == vibeterm_status::PtyInputKind::UserAction
                && vibeterm_status::is_pty_submit_input(&data)
            {
                if let Ok(Some(_)) = state.tasks.mark_terminal_turn_started(id) {
                    tasks_dirty = true;
                }
            }
            // 快照 Arc 后立即释放 detectors 外锁(与 status-tick 同模式):
            // 内锁可能被 PTY 读线程长持,持外锁等内锁会让所有 write_pty 堆积。
            let det = state
                .status_detectors
                .lock()
                .ok()
                .and_then(|m| m.get(&id).cloned());
            if let Some(d) = det {
                let flipped = d
                    .lock()
                    .ok()
                    .and_then(|mut det| det.mark_user_input_bytes(&data).map(|s| (s, det.epoch())));
                // WaitingInput→Running(用户已应答):立即回写聚合,圆点不等下一个 chunk。
                // 每个 WaitingInput episode 只翻一次,不在键入热路径上引入额外开销。
                if let Some((s, epoch)) = flipped {
                    if let Ok(Some(_)) = state
                        .tasks
                        .update_terminal_status_with_epoch(id, s, false, epoch)
                    {
                        tasks_dirty = true;
                    }
                }
            }
            if tasks_dirty {
                emit_tasks_changed(&app, &state.tasks);
            }
        }
    }
    // 阻塞 I/O 走 spawn_blocking:前台进程不读 stdin 且 PTY 输入队列满时 write_all 挂住,
    // 不能占死 tokio worker(否则其他终端的 spawn/close/resize IPC 一起卡)。
    let terminals = state.terminals.clone();
    tokio::task::spawn_blocking(move || terminals.write(id, &data))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("write_pty:join:{e}"),
        })?
        .map_err(|e| match e {
            vibeterm_core::TerminalRegistryError::NotFound(id) => IpcError::NotFound {
                resource: "terminal".into(),
                id: id.to_string(),
            },
            other => IpcError::Unknown {
                trace_id: format!("write_pty:{other}"),
            },
        })
}

#[tauri::command]
pub(crate) async fn resize_pty(
    id: TerminalId,
    rows: u16,
    cols: u16,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> IpcResult<()> {
    require_terminal_access(&window, &state, id)?;
    // PTY 尺寸幂等(见 Terminal::resize):同尺寸 no-op。前端在视图变可见时会无条件断言
    // 本视图尺寸,以修"浮窗调尺寸后 PTY 停在浮窗尺寸、返回主窗 fit 是 no-op 不下发"的错乱。
    state
        .terminals
        .resize(id, rows, cols)
        .map_err(|e| match e {
            vibeterm_core::TerminalRegistryError::NotFound(id) => IpcError::NotFound {
                resource: "terminal".into(),
                id: id.to_string(),
            },
            other => IpcError::Unknown {
                trace_id: format!("resize_pty:{other}"),
            },
        })?;
    Ok(())
}

// 设置页用:返回当前生效的 clipboard images dir 绝对路径(便于 UI 显示)
#[tauri::command]
pub(crate) async fn get_clipboard_images_dir(window: tauri::WebviewWindow) -> IpcResult<String> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| {
        vibeterm_config::clipboard_images_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| IpcError::Unknown {
                trace_id: format!("get_clipboard_images_dir:{e}"),
            })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("get_clipboard_images_dir:join:{e}"),
    })?
}

// 设置页"打开目录"按钮:在 Finder / Explorer / 文件管理器里打开
#[tauri::command]
pub(crate) async fn open_clipboard_images_dir(window: tauri::WebviewWindow) -> IpcResult<()> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| {
        let dir = vibeterm_config::clipboard_images_dir().map_err(|e| IpcError::Unknown {
            trace_id: format!("open_clipboard_images_dir:dir:{e}"),
        })?;
        tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| IpcError::Unknown {
            trace_id: format!("open_clipboard_images_dir:open:{e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("open_clipboard_images_dir:join:{e}"),
    })?
}

// 设置页"清空所有"按钮:仅在默认缓存目录或带标记文件的目录里删除 VibeTerm 命名普通 PNG
#[tauri::command]
pub(crate) async fn clear_clipboard_images(window: tauri::WebviewWindow) -> IpcResult<usize> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| {
        let dir = vibeterm_config::clipboard_images_dir().map_err(|e| IpcError::Unknown {
            trace_id: format!("clear_clipboard_images:dir:{e}"),
        })?;
        let removed =
            vibeterm_config::clear_clipboard_images_in(&dir).map_err(|e| IpcError::Unknown {
                trace_id: format!("clear_clipboard_images:clear:{e}"),
            })?;
        tracing::info!(removed, "clear_clipboard_images");
        Ok(removed)
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("clear_clipboard_images:join:{e}"),
    })?
}

const MAX_CLIPBOARD_RGBA_BYTES: usize = 64 * 1024 * 1024;
const MAX_PNG_PREALLOC_BYTES: usize = 4 * 1024 * 1024;

/// 校验剪贴板 RGBA 缓冲尺寸并计算内容 hash(含宽高,防止相同像素字节、不同宽高发生 hash 碰撞)。
pub(crate) fn validate_and_hash_rgba(w: u32, h: u32, rgba: &[u8]) -> IpcResult<String> {
    let expected = (w as u64)
        .checked_mul(h as u64)
        .and_then(|px| px.checked_mul(4))
        .and_then(|b| usize::try_from(b).ok());
    if w == 0 || h == 0 || expected != Some(rgba.len()) {
        return Err(IpcError::Unknown {
            trace_id: format!(
                "paste_clipboard:invalid_dimensions:{w}x{h}:len={}",
                rgba.len()
            ),
        });
    }
    if rgba.len() > MAX_CLIPBOARD_RGBA_BYTES {
        return Err(IpcError::PermissionDenied {
            reason: format!(
                "clipboard image too large ({} bytes, max {})",
                rgba.len(),
                MAX_CLIPBOARD_RGBA_BYTES
            ),
        });
    }
    let mut hasher = blake3::Hasher::new();
    hasher.update(&w.to_le_bytes());
    hasher.update(&h.to_le_bytes());
    hasher.update(rgba);
    let hex = hasher.finalize().to_hex();
    Ok(hex.as_str()[..16].to_string())
}

// 一次性读剪贴板图片 → 编 PNG → 存盘,返回绝对路径(无图返回 None)。
// 把整条链放 Rust:
//   1) 走 tauri-plugin-clipboard-manager(包 arboard),直接 OS 级访问
//   2) image crate 编 PNG(剪贴板返回 RGBA raw)
//   3) vibeterm-config FIFO 落盘
// 前端 Cmd+V 主动调用,绕开 WebView paste 事件的 image content 兼容性问题。
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum PasteResult {
    /// 优先:剪贴板里有文件 URL → 直接插路径(避开 Finder Cmd+C 图片
    /// 把缩略 icon 放进 bitmap 字段的陷阱)
    Files {
        paths: Vec<String>,
    },
    /// 剪贴板里是 image bitmap(截图工具) → Rust 后台编 PNG + 落盘
    Image {
        path: String,
    },
    /// 纯文本 → 走 xterm.paste(保留 bracketed paste 行为)
    Text {
        text: String,
    },
    Empty,
}

// 一次 IPC 同时尝试 image + text,省一次往返。
// image 优先(screenshot 场景同时有 text 时仍应注入图);无图 fallback text。
//
// 命名策略:**内容 hash**(blake3 截前 16 hex 字符,含宽高)— 同一截图反复粘贴
// 命中同一文件,二次秒返回 + 不占额外磁盘。也避免了"异步落盘"竞态
// (codex/claude-code 等 TUI 立即去 image::image_dimensions 读文件,
// 必须返回前文件已就位)。
#[tauri::command]
pub(crate) async fn paste_clipboard(app: AppHandle) -> IpcResult<PasteResult> {
    use std::time::Instant;
    let t0 = Instant::now();

    // 优先 1:剪贴板含文件 URL(Finder Cmd+C 图片/文件 → 路径直插)
    // macOS AppKit 要求 NSPasteboard 在主线程访问;通过 run_on_main_thread + sync_channel(1) 派发。
    #[cfg(target_os = "macos")]
    let files = {
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        if app
            .run_on_main_thread(move || {
                let _ = tx.send(clipboard_files::read_clipboard_files());
            })
            .is_ok()
        {
            tokio::task::spawn_blocking(move || rx.recv().unwrap_or_default())
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        }
    };
    #[cfg(not(target_os = "macos"))]
    let files = tokio::task::spawn_blocking(clipboard_files::read_clipboard_files)
        .await
        .unwrap_or_default();

    if !files.is_empty() {
        tracing::debug!(
            n = files.len(),
            total_ms = t0.elapsed().as_millis() as u64,
            "paste_clipboard files"
        );
        return Ok(PasteResult::Files { paths: files });
    }

    tokio::task::spawn_blocking(move || {
        let clip = app.clipboard();

        if let Ok(img) = clip.read_image() {
            let (w, h) = (img.width(), img.height());
            let rgba = img.rgba();
            let t_read = t0.elapsed();

            // 尺寸校验 + 容量上限 + 含宽高的内容 hash(防碰撞与 OOM)
            let short = validate_and_hash_rgba(w, h, rgba)?;
            let dir = vibeterm_config::clipboard_images_dir().map_err(|e| IpcError::Unknown {
                trace_id: format!("paste_clipboard:dir:{e}"),
            })?;
            let target = dir.join(format!("{short}.png"));
            let target_str = target.to_string_lossy().into_owned();

            // 普通文件已存在(不跟随符号链接)→ 直接返回,跳过编码 + 写盘
            if std::fs::symlink_metadata(&target)
                .map(|m| m.file_type().is_file())
                .unwrap_or(false)
            {
                // 刷新 mtime,让 FIFO 清理把它当"最近用过"留到最后
                if let Ok(f) = std::fs::OpenOptions::new().write(true).open(&target) {
                    let _ = f.set_modified(std::time::SystemTime::now());
                }
                tracing::debug!(
                    hash = short,
                    total_ms = t0.elapsed().as_millis() as u64,
                    "paste_clipboard image (hit cache)"
                );
                return Ok(PasteResult::Image { path: target_str });
            }

            // 首次见到此图 → 同步编 PNG + 落盘(codex 进程后续读盘必须命中)
            use image::codecs::png::{CompressionType, FilterType, PngEncoder};
            use image::{ExtendedColorType, ImageEncoder};
            let t_enc_start = Instant::now();
            let mut png_bytes: Vec<u8> = Vec::with_capacity(rgba.len().min(MAX_PNG_PREALLOC_BYTES));
            let encoder = PngEncoder::new_with_quality(
                &mut png_bytes,
                CompressionType::Fast,
                FilterType::NoFilter,
            );
            encoder
                .write_image(rgba, w, h, ExtendedColorType::Rgba8)
                .map_err(|e| IpcError::Unknown {
                    trace_id: format!("paste_clipboard:encode:{e}"),
                })?;
            let t_encode = t_enc_start.elapsed();

            vibeterm_config::save_clipboard_image_at(&target, &png_bytes).map_err(|e| {
                IpcError::Unknown {
                    trace_id: format!("paste_clipboard:save:{e}"),
                }
            })?;
            // FIFO 清理(用统一上限)
            let (max_count, max_bytes) = vibeterm_config::clipboard_images_caps();
            let _ = vibeterm_config::enforce_clipboard_images_caps(&dir, max_count, max_bytes);

            tracing::info!(
                w,
                h,
                hash = short,
                png_kb = png_bytes.len() / 1024,
                read_ms = t_read.as_millis() as u64,
                encode_ms = t_encode.as_millis() as u64,
                total_ms = t0.elapsed().as_millis() as u64,
                "paste_clipboard image (saved)"
            );
            return Ok(PasteResult::Image { path: target_str });
        }
        if let Ok(text) = clip.read_text() {
            if !text.is_empty() {
                tracing::debug!(
                    len = text.len(),
                    total_ms = t0.elapsed().as_millis() as u64,
                    "paste_clipboard text"
                );
                return Ok(PasteResult::Text { text });
            }
        }
        Ok(PasteResult::Empty)
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("paste_clipboard:join:{e}"),
    })?
}

// 写文本进系统剪贴板 —— 右键菜单"复制"用。
// 不走 navigator.clipboard.writeText:WebView(尤其 Windows WebView2)要求页面有焦点 +
// clipboard-write 权限,右键菜单弹出后焦点已漂移 → 静默失败。Rust 侧 arboard 无此约束。
#[tauri::command]
pub(crate) async fn write_clipboard_text(app: AppHandle, text: String) -> IpcResult<()> {
    tokio::task::spawn_blocking(move || {
        app.clipboard()
            .write_text(text)
            .map_err(|e| IpcError::Unknown {
                trace_id: format!("write_clipboard_text:{e}"),
            })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("write_clipboard_text:join:{e}"),
    })?
}

// 读 PTY 当前生效尺寸 (rows, cols)。前端在视图变可见时用它判断 PTY 是否被别的视图
// (浮窗)改过尺寸 → 不一致说明隐藏期按别的宽度消费了 TUI 重绘、buffer 已污染,需清屏重绘。
#[tauri::command]
pub(crate) async fn terminal_size(
    id: TerminalId,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> IpcResult<(u16, u16)> {
    require_terminal_access(&window, &state, id)?;
    state.terminals.size(id).map_err(|e| match e {
        vibeterm_core::TerminalRegistryError::NotFound(id) => IpcError::NotFound {
            resource: "terminal".into(),
            id: id.to_string(),
        },
        other => IpcError::Unknown {
            trace_id: format!("terminal_size:{other}"),
        },
    })
}

// 取消订阅(浮窗 Terminal 组件 onCleanup;**不** 关闭 PTY)
#[tauri::command]
pub(crate) async fn detach_terminal(
    id: TerminalId,
    sink_id: u64,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> IpcResult<()> {
    require_terminal_access(&window, &state, id)?;
    state
        .terminals
        .detach_sink(id, sink_id)
        .map_err(|e| match e {
            vibeterm_core::TerminalRegistryError::NotFound(id) => IpcError::NotFound {
                resource: "terminal".into(),
                id: id.to_string(),
            },
            other => IpcError::Unknown {
                trace_id: format!("detach:{other}"),
            },
        })
}

#[tauri::command]
pub(crate) async fn close_pty(
    id: TerminalId,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<()> {
    require_terminal_access(&window, &state, id)?;
    let _ = state.tasks.detach_terminal(id);
    // 幂等 slot 映射也要清,不然下次同 slot spawn 还会 attach 死 PTY
    let _ = state.tasks.unbind_terminal(id);
    // 清掉 status detector 注册 — 全局 tick 任务随即不再 tick 它
    if let Ok(mut map) = state.status_detectors.lock() {
        map.remove(&id);
    }
    let terminals = state.terminals.clone();
    let r = tokio::task::spawn_blocking(move || terminals.close(id))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("close_pty:join:{e}"),
        })?
        .map_err(|e| match e {
            vibeterm_core::TerminalRegistryError::NotFound(id) => IpcError::NotFound {
                resource: "terminal".into(),
                id: id.to_string(),
            },
            other => IpcError::Unknown {
                trace_id: format!("close_pty:{other}"),
            },
        });
    emit_tasks_changed(&app, &state.tasks);
    let app_badge = app.clone();
    let tasks_badge = state.tasks.clone();
    let _ = tokio::task::spawn_blocking(move || refresh_dock_badge(&app_badge, &tasks_badge)).await;
    r
}

// ---- shell defaults ----
#[cfg(not(target_os = "windows"))]
pub(crate) fn default_shell() -> &'static str {
    for candidate in ["/bin/zsh", "/bin/bash", "/bin/sh"] {
        if std::path::Path::new(candidate).exists() {
            return candidate;
        }
    }
    "/bin/sh"
}

/// macOS: 直接通过 XNU `proc_pidinfo(PROC_PIDVNODEPATHINFO)` 系统调用读取进程内核 cwd。
/// 相比旧的 `lsof -p <pid>` 子进程方案:
///   - 0 fork / 0 管道 FD / ~2µs 完成(100 并发任务下消除每秒数十次 `lsof` 子进程风暴);
///   - 直接拿内核 vnode 原始 UTF-8 字节,不受 GUI 非 UTF-8 locale 下 `lsof` `\xNN` 转义影响;
///   - 不扫描系统其它挂载点,不会因无关 NFS/SMB 挂起阻塞。
#[cfg(target_os = "macos")]
pub(crate) fn kernel_cwd_of(pid: u32) -> Option<String> {
    let Ok(pid_i32) = libc::c_int::try_from(pid) else {
        return None;
    };
    if pid_i32 <= 0 {
        return None;
    }
    // SAFETY: proc_vnodepathinfo 为纯 POD C 结构体, 全零初始化合法;
    // proc_pidinfo 返回写入字节数 >= expected 时 pvi_cdir.vip_path 含以 NUL 结尾的 UTF-8 路径。
    unsafe {
        let mut info: libc::proc_vnodepathinfo = std::mem::zeroed();
        let expected = std::mem::size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
        let ret = libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&mut info as *mut libc::proc_vnodepathinfo).cast::<libc::c_void>(),
            expected,
        );
        if ret < expected {
            return None;
        }
        let max_len = std::mem::size_of_val(&info.pvi_cdir.vip_path);
        let raw = std::slice::from_raw_parts(info.pvi_cdir.vip_path.as_ptr().cast::<u8>(), max_len);
        let nul_pos = raw.iter().position(|&b| b == 0).unwrap_or(max_len);
        if nul_pos == 0 {
            return None;
        }
        std::str::from_utf8(&raw[..nul_pos]).ok().map(str::to_owned)
    }
}

/// 净化 Windows 内核进程 cwd:剥离本地 `\\?\<Drive>:` 前缀并裁剪非根尾随 `\`(保留 `C:\`)。
#[cfg(any(target_os = "windows", test))]
pub(crate) fn normalize_windows_kernel_cwd(raw: &str) -> String {
    let mut s = vibeterm_config::strip_verbatim_drive(raw);
    while s.len() > 3 && s.ends_with('\\') {
        s.pop();
    }
    s
}

/// Windows: sysinfo 拿进程 cwd(内核侧真实工作目录,等价 lsof cwd)。
/// 显式开启 `with_cwd(UpdateKind::OnlyIfNotSet)`,否则默认 refresh 不拉取 cwd。
#[cfg(target_os = "windows")]
pub(crate) fn kernel_cwd_of(pid: u32) -> Option<String> {
    use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};
    let mut sys = System::new();
    let target = Pid::from_u32(pid);
    sys.refresh_processes_specifics(
        ProcessesToUpdate::Some(&[target]),
        true,
        ProcessRefreshKind::nothing().with_cwd(UpdateKind::OnlyIfNotSet),
    );
    sys.process(target)?
        .cwd()
        .map(|p| normalize_windows_kernel_cwd(&p.to_string_lossy()))
}

/// Linux: 直接读 `/proc/<pid>/cwd` 符号链接拿进程真实 cwd。
#[cfg(target_os = "linux")]
pub(crate) fn kernel_cwd_of(pid: u32) -> Option<String> {
    std::fs::read_link(format!("/proc/{pid}/cwd"))
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
}

#[cfg(not(any(target_os = "macos", target_os = "windows", target_os = "linux")))]
pub(crate) fn kernel_cwd_of(_pid: u32) -> Option<String> {
    None
}

/// 过滤非法 / UNC / 设备 / NUL cwd,防止远程终端伪造 OSC 7/633 把 cwd 指向 UNC 触发 SMB 外连。
pub(crate) fn sanitize_cwd(raw: String) -> Option<String> {
    if raw.is_empty() || raw.contains('\0') || vibeterm_config::is_unc_or_device_path(&raw) {
        return None;
    }
    Some(raw)
}

fn osc_cwd_of_map(
    status_detectors: &crate::bridge::DetectorMap,
    terminal_id: TerminalId,
) -> Option<String> {
    // 先 clone Arc 并立即释放 status_detectors 外锁,严禁持外锁等内锁。
    let det = status_detectors
        .lock()
        .ok()
        .and_then(|m| m.get(&terminal_id).cloned())?;
    let cwd = det
        .lock()
        .ok()
        .and_then(|d| d.current_cwd().map(str::to_string))?;
    sanitize_cwd(cwd)
}

pub(crate) fn terminal_cwd_for_parts(
    terminals: &vibeterm_core::TerminalRegistry,
    _tasks: &TaskRegistry,
    status_detectors: &crate::bridge::DetectorMap,
    terminal_id: TerminalId,
) -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        if let Some(cwd) = osc_cwd_of_map(status_detectors, terminal_id) {
            return Some(cwd);
        }
        terminals
            .pid_of(terminal_id)
            .and_then(kernel_cwd_of)
            .and_then(sanitize_cwd)
    }
    #[cfg(not(target_os = "windows"))]
    {
        if let Some(cwd) = terminals
            .pid_of(terminal_id)
            .and_then(kernel_cwd_of)
            .and_then(sanitize_cwd)
        {
            return Some(cwd);
        }
        osc_cwd_of_map(status_detectors, terminal_id)
    }
}

/// 取某终端当前 cwd(per-terminal 完成检测用):
///   - 非 Windows:优先内核权威 cwd(macOS lsof / Linux /proc),不可用时回退 OSC 7/633;
///   - Windows:PowerShell 的 PEB cwd 停留在启动目录(`Set-Location` 不改 Win32 进程工作目录),
///     故优先使用已经过本地主机与 UNC/NUL 校验的 OSC 7/9;9/633 cwd,缺失时再回退内核 cwd。
pub(crate) fn terminal_cwd_for(state: &AppState, terminal_id: TerminalId) -> Option<String> {
    terminal_cwd_for_parts(
        &state.terminals,
        &state.tasks,
        &state.status_detectors,
        terminal_id,
    )
}

/// 拿某个 terminal 当前 cwd:
///   - 非 Windows:优先内核 cwd(lsof / /proc,走 spawn_blocking),回退 OSC 7/633;
///   - Windows:优先已校验的 OSC cwd(解决 PowerShell PEB cwd 冻结),回退内核 sysinfo cwd。
/// 双路径都失败返回 None.
#[tauri::command]
pub(crate) async fn get_terminal_cwd(
    terminal_id: TerminalId,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> IpcResult<Option<String>> {
    require_terminal_access(&window, &state, terminal_id)?;
    #[cfg(target_os = "windows")]
    if let Some(cwd) = osc_cwd_of_map(&state.status_detectors, terminal_id) {
        return Ok(Some(cwd));
    }
    if let Some(pid) = state.terminals.pid_of(terminal_id) {
        let kernel = tokio::task::spawn_blocking(move || kernel_cwd_of(pid))
            .await
            .map_err(|e| IpcError::Unknown {
                trace_id: format!("get_terminal_cwd:join:{e}"),
            })?;
        if let Some(cwd) = kernel.and_then(sanitize_cwd) {
            return Ok(Some(cwd));
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(osc_cwd_of_map(&state.status_detectors, terminal_id))
    }
    #[cfg(target_os = "windows")]
    {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_and_hash_rgba_rejects_bad_dims_and_separates_dimensions() {
        // 零宽高 / 乘法溢出 / 长度不匹配
        assert!(validate_and_hash_rgba(0, 10, &[]).is_err());
        assert!(validate_and_hash_rgba(10, 0, &[]).is_err());
        assert!(validate_and_hash_rgba(u32::MAX, u32::MAX, &[0u8; 4]).is_err());
        assert!(validate_and_hash_rgba(2, 2, &[0u8; 12]).is_err());

        // 相同像素字节、不同宽高(1x4 vs 2x2)必须产出不同 hash,避免碰撞
        let pixels = vec![0xAAu8; 16];
        let h_1x4 = validate_and_hash_rgba(1, 4, &pixels).unwrap();
        let h_2x2 = validate_and_hash_rgba(2, 2, &pixels).unwrap();
        assert_eq!(h_1x4.len(), 16);
        assert_eq!(h_2x2.len(), 16);
        assert_ne!(h_1x4, h_2x2);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_kernel_cwd_of_uses_proc_pidinfo_and_preserves_utf8() {
        let got = kernel_cwd_of(std::process::id()).expect("proc_pidinfo should read own cwd");
        let expected = std::env::current_dir()
            .unwrap()
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(got, expected);

        // 验证中文子进程目录读取无 `\xNN` 转义、0 子进程泄露
        let tmp = tempfile::tempdir().unwrap();
        let cjk_dir = tmp.path().join("跨任务军团-剧场测试");
        std::fs::create_dir_all(&cjk_dir).unwrap();
        let canon_cjk = cjk_dir.canonicalize().unwrap();
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("2")
            .current_dir(&canon_cjk)
            .spawn()
            .unwrap();
        let child_cwd = kernel_cwd_of(child.id());
        let _ = child.kill();
        let _ = child.wait();
        assert_eq!(
            child_cwd.as_deref(),
            Some(canon_cjk.to_string_lossy().as_ref())
        );
    }

    #[test]
    fn sanitize_cwd_rejects_unc_device_and_nul() {
        assert!(sanitize_cwd(r"\\evil\share".into()).is_none());
        assert!(sanitize_cwd("//evil/share".into()).is_none());
        assert!(sanitize_cwd("/tmp/a\0b".into()).is_none());
        assert!(sanitize_cwd(String::new()).is_none());
        assert_eq!(
            sanitize_cwd("/Users/demo/repo".into()).as_deref(),
            Some("/Users/demo/repo")
        );
    }

    #[test]
    fn powershell_detection_and_init_args_escape_quotes() {
        assert!(is_powershell("pwsh"));
        assert!(is_powershell("pwsh.exe"));
        assert!(is_powershell(r"C:\Program Files\PowerShell\7\pwsh.exe"));
        assert!(is_powershell(
            r"C:\Windows\System32\WindowsPowerShell\v1.0\PowerShell.EXE"
        ));
        assert!(!is_powershell(r"C:\Windows\System32\cmd.exe"));
        assert!(!is_powershell("/bin/zsh"));

        let args = pwsh_init_args(std::path::Path::new(
            r"\\?\C:\Users\O'Brien\AppData\Roaming\VibeTerm\shell-integration\pwsh\init.ps1",
        ));
        assert_eq!(
            args,
            vec![
                "-NoExit",
                "-ExecutionPolicy",
                "Bypass",
                "-Command",
                r"& { try { . 'C:\Users\O''Brien\AppData\Roaming\VibeTerm\shell-integration\pwsh\init.ps1' } catch {} }",
            ]
        );
        // 核验 init.ps1 兼容 Windows PowerShell 5.1(不含 PS 6+ 专有 `e 与 &&)并含全部 OSC 钩子
        assert!(!PWSH_INIT_SCRIPT.contains("`e"));
        assert!(!PWSH_INIT_SCRIPT.contains("&&"));
        assert!(PWSH_INIT_SCRIPT.contains("$global:__VibeTermHooked"));
        assert!(PWSH_INIT_SCRIPT.contains("133;D;"));
        assert!(PWSH_INIT_SCRIPT.contains("133;A"));
        assert!(PWSH_INIT_SCRIPT.contains("133;B"));
        assert!(PWSH_INIT_SCRIPT.contains("133;C"));
        assert!(PWSH_INIT_SCRIPT.contains("9;9;"));
        assert!(PWSH_INIT_SCRIPT.contains("7;file://localhost/"));
        assert!(PWSH_INIT_SCRIPT.contains("AcceptLine()"));
    }

    #[test]
    fn normalize_windows_kernel_cwd_strips_verbatim_and_non_root_trailing_backslash() {
        assert_eq!(
            normalize_windows_kernel_cwd(r"\\?\C:\Users\Alice\proj\"),
            r"C:\Users\Alice\proj"
        );
        assert_eq!(normalize_windows_kernel_cwd(r"\\?\C:\"), r"C:\");
        assert_eq!(normalize_windows_kernel_cwd(r"C:\"), r"C:\");
        // UNC verbatim 保留原样,随后被 sanitize_cwd 拒绝
        assert!(sanitize_cwd(normalize_windows_kernel_cwd(r"\\?\UNC\server\share\")).is_none());
    }
}
