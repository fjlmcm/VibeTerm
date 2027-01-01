//! Theme / Config / Keybindings / Prompts / Custom Actions / statusline IPC。
//! 从 main.rs 拆出(行为不变)。

use std::sync::Mutex;

use tauri::{AppHandle, Emitter};
use vibeterm_config::actions::{ActionMode, ActionsFile};
use vibeterm_config::{Config, EnvFile, KeybindingsFile, PromptsFile, Theme};
use vibeterm_ipc::{IpcError, IpcResult, TerminalId};

use crate::{
    emit_tasks_changed, map_task_err, require_main_window, require_terminal_access, AppState,
};

/// 串行化 `config.toml` 的读-改-写(set_shell_integration / set_auto_check_updates / set_active_theme),
/// 防止并发 IPC 请求读到旧配置相互覆盖。
static CONFIG_RW_LOCK: Mutex<()> = Mutex::new(());

async fn mutate_config<F>(op: &'static str, mutate: F) -> IpcResult<()>
where
    F: FnOnce(&mut Config) + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        let _guard = CONFIG_RW_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        let mut cfg = Config::load().map_err(|e| IpcError::Unknown {
            trace_id: format!("config:{e}"),
        })?;
        mutate(&mut cfg);
        cfg.save().map_err(|e| IpcError::Unknown {
            trace_id: format!("save:{e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("{op}:join:{e}"),
    })?
}

/// 打开配置目录(在 Finder / Explorer / 文件管理器中展示)。
#[tauri::command]
pub(crate) async fn open_config_dir(window: tauri::WebviewWindow) -> IpcResult<()> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| {
        let dir = vibeterm_config::config_dir().map_err(|e| IpcError::Unknown {
            trace_id: format!("open_config_dir:dir:{e}"),
        })?;
        let dir = vibeterm_config::canonicalize_clean(&dir).unwrap_or(dir);
        tauri_plugin_opener::open_path(&dir, None::<&str>).map_err(|e| IpcError::Unknown {
            trace_id: format!("open_config_dir:open:{e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("open_config_dir:join:{e}"),
    })?
}

#[tauri::command]
pub(crate) async fn get_config() -> IpcResult<Config> {
    tokio::task::spawn_blocking(|| {
        Config::load().map_err(|e| IpcError::Unknown {
            trace_id: format!("config:{e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("get_config:join:{e}"),
    })?
}

#[tauri::command]
pub(crate) async fn set_shell_integration(
    enabled: bool,
    window: tauri::WebviewWindow,
) -> IpcResult<()> {
    require_main_window(&window)?;
    mutate_config("set_shell_integration", move |cfg| {
        cfg.shell_integration = enabled;
    })
    .await
}

/// 跨任务 AI 沟通桥接与全局 `vibeterm` Skill 托管开关(`config.toml` `agent_bridge`,默认 true)。
#[tauri::command]
pub(crate) async fn set_agent_bridge(enabled: bool, window: tauri::WebviewWindow) -> IpcResult<()> {
    require_main_window(&window)?;
    let res = mutate_config("set_agent_bridge", move |cfg| {
        cfg.agent_bridge = enabled;
    })
    .await;
    crate::invalidate_agent_bridge_cache();
    if res.is_ok() {
        let _ = tokio::task::spawn_blocking(move || {
            crate::skill_sync::sync_global_skills(enabled);
        })
        .await;
    }
    res
}

/// 新建任务在任务列表中的默认插入位置(`top` / `bottom`)。
#[tauri::command]
pub(crate) async fn set_new_task_position(
    position: vibeterm_config::NewTaskPosition,
    window: tauri::WebviewWindow,
) -> IpcResult<()> {
    require_main_window(&window)?;
    mutate_config("set_new_task_position", move |cfg| {
        cfg.new_task_position = position;
    })
    .await
}

/// 军团子 Worker 最大同时运行并发数(`1..=64`,默认 `6`)。
#[tauri::command]
pub(crate) async fn set_max_concurrent_workers(
    count: u32,
    window: tauri::WebviewWindow,
) -> IpcResult<()> {
    require_main_window(&window)?;
    let clamped = count.clamp(1, 64);
    mutate_config("set_max_concurrent_workers", move |cfg| {
        cfg.max_concurrent_workers = clamped;
    })
    .await
}

/// 启动时自动检查更新开关。关闭后开箱完全不主动联网。
#[tauri::command]
pub(crate) async fn set_auto_check_updates(
    enabled: bool,
    window: tauri::WebviewWindow,
) -> IpcResult<()> {
    require_main_window(&window)?;
    mutate_config("set_auto_check_updates", move |cfg| {
        cfg.auto_check_updates = enabled;
    })
    .await
}

#[tauri::command]
pub(crate) async fn set_active_theme(
    id: String,
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> IpcResult<Theme> {
    require_main_window(&window)?;
    let id_for_cfg = id.clone();
    mutate_config("set_active_theme", move |cfg| {
        cfg.active_theme = id_for_cfg;
    })
    .await?;
    let theme = tokio::task::spawn_blocking(move || vibeterm_config::get_theme(&id))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("set_active_theme:theme:{e}"),
        })?;
    let _ = app.emit("theme_changed", &theme);
    Ok(theme)
}

#[tauri::command]
pub(crate) async fn list_themes() -> IpcResult<Vec<Theme>> {
    tokio::task::spawn_blocking(vibeterm_config::load_all_themes)
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("list_themes:join:{e}"),
        })
}

#[tauri::command]
pub(crate) async fn get_theme(id: String) -> IpcResult<Theme> {
    tokio::task::spawn_blocking(move || vibeterm_config::get_theme(&id))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("get_theme:join:{e}"),
        })
}

// env.toml 管理
#[tauri::command]
pub(crate) async fn get_env_file(window: tauri::WebviewWindow) -> IpcResult<EnvFile> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| {
        EnvFile::load().map_err(|e| IpcError::Unknown {
            trace_id: format!("env_load:{e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("get_env_file:join:{e}"),
    })?
}

#[tauri::command]
pub(crate) async fn save_env_file(file: EnvFile, window: tauri::WebviewWindow) -> IpcResult<()> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || {
        file.save().map_err(|e| IpcError::Unknown {
            trace_id: format!("env_save:{e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("save_env_file:join:{e}"),
    })?
}

// keybindings.toml
#[tauri::command]
pub(crate) async fn get_keybindings() -> IpcResult<KeybindingsFile> {
    tokio::task::spawn_blocking(KeybindingsFile::load)
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("get_keybindings:join:{e}"),
        })
}

/// 返回当前平台的内置默认快捷键(只读共享查询,主窗与浮窗均可调)。
#[tauri::command]
pub fn get_default_keybindings() -> KeybindingsFile {
    KeybindingsFile::default()
}

#[tauri::command]
pub(crate) async fn save_keybindings(
    file: KeybindingsFile,
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> IpcResult<()> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || {
        file.save().map_err(|e| IpcError::Unknown {
            trace_id: format!("kb_save:{e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("save_keybindings:join:{e}"),
    })??;
    let _ = app.emit("keybindings_changed", ());
    Ok(())
}

/// 立即对指定 terminal 的 shell pid 做一次 agent 嗅探, 不等 3s 后台轮询.
/// PromptPicker 弹出时调一次, 确保 kind 与"用户当前焦点所在终端"一致.
/// 返回识别到的 agent kind(`claude` / `codex` / ...),未识别或无 pid → None.
#[tauri::command]
pub(crate) async fn detect_agent_for_terminal(
    terminal_id: TerminalId,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> IpcResult<Option<String>> {
    require_terminal_access(&window, &state, terminal_id)?;
    let pid = state.terminals.pid_of(terminal_id);
    let kind = match pid {
        Some(pid) => {
            crate::join_blocking_or(
                tokio::task::spawn_blocking(move || {
                    vibeterm_status::ProcessTable::snapshot()
                        .detect_agent_for_shell(pid)
                        .map(|k| k.as_str().to_string())
                }),
                None,
                "detect_agent_for_terminal",
            )
            .await
        }
        None => None,
    };
    tracing::info!(terminal_id, agent_kind = ?kind, "detect_agent_for_terminal");
    Ok(kind)
}

/// 重置所有 prompts 为内置默认值. 删 prompts.toml, 下次 load 返回 default.
#[tauri::command]
pub(crate) async fn reset_prompts(window: tauri::WebviewWindow) -> IpcResult<PromptsFile> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| {
        let p = vibeterm_config::prompts_toml_path().map_err(|e| IpcError::Unknown {
            trace_id: format!("prompts_path:{e}"),
        })?;
        if p.exists() {
            std::fs::remove_file(&p).map_err(|e| IpcError::Unknown {
                trace_id: format!("prompts_rm:{e}"),
            })?;
        }
        Ok(PromptsFile::load())
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("reset_prompts:join:{e}"),
    })?
}

/// 重置所有快捷键为内置默认值. 删 keybindings.toml, 下次 load 返回 default.
#[tauri::command]
pub(crate) async fn reset_keybindings(
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> IpcResult<KeybindingsFile> {
    require_main_window(&window)?;
    let loaded = tokio::task::spawn_blocking(|| {
        let p = vibeterm_config::keybindings_toml_path().map_err(|e| IpcError::Unknown {
            trace_id: format!("kb_path:{e}"),
        })?;
        if p.exists() {
            std::fs::remove_file(&p).map_err(|e| IpcError::Unknown {
                trace_id: format!("kb_rm:{e}"),
            })?;
        }
        Ok(KeybindingsFile::load())
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("reset_keybindings:join:{e}"),
    })??;
    let _ = app.emit("keybindings_changed", ());
    Ok(loaded)
}

// prompts.toml
#[tauri::command]
pub(crate) async fn get_prompts(window: tauri::WebviewWindow) -> IpcResult<PromptsFile> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(PromptsFile::load)
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("get_prompts:join:{e}"),
        })
}

#[tauri::command]
pub(crate) async fn save_prompts(file: PromptsFile, window: tauri::WebviewWindow) -> IpcResult<()> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || {
        file.save().map_err(|e| IpcError::Unknown {
            trace_id: format!("prompts_save:{e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("save_prompts:join:{e}"),
    })?
}

// ---- Custom Actions ----

/// 启动时拿上次激活的 task id
#[tauri::command]
pub(crate) async fn get_active_task(
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
) -> IpcResult<Option<vibeterm_ipc::TaskId>> {
    require_main_window(&window)?;
    Ok(state.tasks.active_main())
}

#[tauri::command]
pub(crate) async fn get_actions(window: tauri::WebviewWindow) -> IpcResult<ActionsFile> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(ActionsFile::load)
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("get_actions:join:{e}"),
        })
}

/// 布局模板列表(命令面板任务预设)。每次读盘,编辑 layouts.toml 即时生效。
#[tauri::command]
pub(crate) async fn list_layouts(
    window: tauri::WebviewWindow,
) -> IpcResult<Vec<vibeterm_config::LayoutTemplate>> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(|| vibeterm_config::LayoutsFile::load().layouts)
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("list_layouts:join:{e}"),
        })
}

/// 执行一个 action。
///
/// 模式:
///   - current_terminal: 写到指定 terminal_id(必传),自动追加 \n
///   - new_task: 创建新 task,命名 "<title>",cwd=$HOME,后台 spawn 由前端触发
///     (本命令只创建 task 并写回 command;前端拿 task_id 后 spawn + write)
///   - insert: 写到指定 terminal_id,不加 \n
///
/// 返回:
///   - current_terminal / insert → ExecuteActionResult::WrittenTo { terminal_id }
///   - new_task → ExecuteActionResult::NewTask { task_id, command }
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, specta::Type)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum ExecuteActionResult {
    WrittenTo {
        terminal_id: vibeterm_ipc::TerminalId,
    },
    NewTask {
        task_id: vibeterm_ipc::TaskId,
        command: String,
    },
}

#[tauri::command]
pub(crate) async fn execute_action(
    action_id: String,
    terminal_id: Option<vibeterm_ipc::TerminalId>,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<ExecuteActionResult> {
    require_main_window(&window)?;
    let actions = tokio::task::spawn_blocking(ActionsFile::load)
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("execute_action:load:{e}"),
        })?;
    let action = actions
        .actions
        .into_iter()
        .find(|a| a.id == action_id)
        .ok_or_else(|| IpcError::NotFound {
            resource: "action".into(),
            id: action_id.clone(),
        })?;

    match action.mode {
        ActionMode::CurrentTerminal | ActionMode::Insert => {
            let tid = terminal_id.ok_or(IpcError::PermissionDenied {
                reason: "current_terminal/insert mode requires terminal_id".into(),
            })?;
            let mut payload = action.command.into_bytes();
            if matches!(action.mode, ActionMode::CurrentTerminal) {
                // 使用 \r(CR)而非 \n(LF):POSIX PTY 下 ICRNL 自动转回车,Windows PowerShell/ConPTY 与
                // raw-mode agent TUI 也均将 \r 识别为提交键。
                payload.push(b'\r');
            }
            if !payload.is_empty() {
                let det = state
                    .status_detectors
                    .lock()
                    .ok()
                    .and_then(|m| m.get(&tid).cloned());
                if let Some(d) = det {
                    let flipped = d
                        .lock()
                        .ok()
                        .and_then(|mut det| det.mark_user_input().map(|s| (s, det.epoch())));
                    if let Some((s, epoch)) = flipped {
                        if let Ok(Some(_)) = state
                            .tasks
                            .update_terminal_status_with_epoch(tid, s, false, epoch)
                        {
                            emit_tasks_changed(&app, &state.tasks);
                        }
                    }
                }
            }
            let terminals = state.terminals.clone();
            tokio::task::spawn_blocking(move || terminals.write(tid, &payload))
                .await
                .map_err(|e| IpcError::Unknown {
                    trace_id: format!("write_join:{e}"),
                })?
                .map_err(|e| IpcError::Unknown {
                    trace_id: format!("write:{e}"),
                })?;
            Ok(ExecuteActionResult::WrittenTo { terminal_id: tid })
        }
        ActionMode::NewTask => {
            let tasks = state.tasks.clone();
            let title = action.title.clone();
            let id = tokio::task::spawn_blocking(move || {
                let prepend = Config::load()
                    .map(|c| c.new_task_position == vibeterm_config::NewTaskPosition::Top)
                    .unwrap_or(false);
                tasks.create_at(title, None, None, prepend)
            })
            .await
            .map_err(|e| IpcError::Unknown {
                trace_id: format!("execute_action:create:{e}"),
            })?
            .map_err(map_task_err)?;
            emit_tasks_changed(&app, &state.tasks);
            Ok(ExecuteActionResult::NewTask {
                task_id: id,
                command: action.command,
            })
        }
    }
}

// ---- statusline.toml IO ----

#[tauri::command]
pub(crate) async fn get_statusline_config(
    window: tauri::WebviewWindow,
) -> IpcResult<vibeterm_config::StatusLineFile> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(vibeterm_config::StatusLineFile::load)
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("get_statusline_config:join:{e}"),
        })
}

#[tauri::command]
pub(crate) async fn save_statusline_config(
    config: vibeterm_config::StatusLineFile,
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> IpcResult<()> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || {
        config.save().map_err(|e| IpcError::Unknown {
            trace_id: format!("statusline save: {e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("save_statusline_config:join:{e}"),
    })??;
    let _ = app.emit("statusline_config_changed", ());
    Ok(())
}
