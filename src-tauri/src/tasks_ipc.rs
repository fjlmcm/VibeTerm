//! Tasks IPC:任务 CRUD / 通知偏好 / 排序与分屏树写回。从 main.rs 拆出(行为不变)。

use tauri::{AppHandle, Emitter, Manager};
use vibeterm_config::NotifyFile;
use vibeterm_ipc::{CreateTaskOpts, IpcError, IpcResult, TaskDto};

use crate::{
    emit_tasks_changed, map_task_err, refresh_dock_badge, require_main_window, require_task_access,
    AppState,
};

// ============================
// IPC commands — Tasks
// ============================

#[tauri::command]
pub(crate) async fn list_tasks(state: tauri::State<'_, AppState>) -> IpcResult<Vec<TaskDto>> {
    let mut list = state.tasks.list().map_err(map_task_err)?;
    crate::enrich_task_dtos(&state, &mut list, true);
    Ok(list)
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, specta::Type)]
pub(crate) struct DroppedFolderInfo {
    pub name: String,
    pub path: String,
}

/// 从规范化目录路径提取默认任务名(取最末级文件夹名;根目录 `/` 或 `C:\` 回退路径本身)。
pub(crate) fn folder_display_name(clean_path: &str) -> String {
    let trimmed = clean_path.trim();
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        return "/".into();
    }
    if stripped.len() == 2 && stripped.as_bytes()[1] == b':' {
        return format!("{stripped}\\");
    }
    stripped
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(stripped)
        .to_string()
}

pub(crate) fn pick_first_dropped_folder(paths: &[String]) -> Option<DroppedFolderInfo> {
    for raw in paths {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.contains('\0')
            || vibeterm_config::is_unc_or_device_path(trimmed)
        {
            continue;
        }
        let p = std::path::Path::new(trimmed);
        #[cfg(target_os = "macos")]
        if p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"))
        {
            continue;
        }
        let Ok(meta) = std::fs::metadata(p) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let clean = vibeterm_config::strip_verbatim_drive(trimmed);
        let name = folder_display_name(&clean);
        return Some(DroppedFolderInfo { name, path: clean });
    }
    None
}

/// 侧栏拖放路径解析:从拖入的路径列表中挑出首个真实本地文件夹,返回其文件夹名与干净路径(忽略普通文件/UNC/.app)。
#[tauri::command]
pub(crate) async fn resolve_dropped_folder(
    paths: Vec<String>,
    window: tauri::WebviewWindow,
) -> IpcResult<Option<DroppedFolderInfo>> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || pick_first_dropped_folder(&paths))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("resolve_dropped_folder:join:{e}"),
        })
}

#[tauri::command]
pub(crate) async fn create_task(
    opts: CreateTaskOpts,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<TaskDto> {
    require_main_window(&window)?;
    let tasks = state.tasks.clone();
    let dto = tokio::task::spawn_blocking(move || {
        let prepend = vibeterm_config::Config::load()
            .map(|c| c.new_task_position == vibeterm_config::NewTaskPosition::Top)
            .unwrap_or(false);
        let id = tasks
            .create_at(opts.name, opts.cwd, opts.worktree, prepend)
            .map_err(map_task_err)?;
        tasks
            .task_dto(id)
            .map_err(map_task_err)?
            .ok_or(IpcError::NotFound {
                resource: "task".into(),
                id: id.to_string(),
            })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("create_task:join:{e}"),
    })??;
    emit_tasks_changed(&app, &state.tasks);
    Ok(dto)
}

#[tauri::command]
pub(crate) async fn close_task(
    id: vibeterm_ipc::TaskId,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<()> {
    require_main_window(&window)?;
    let prev_dto = state.tasks.task_dto(id).ok().flatten();
    let floating_label = prev_dto.as_ref().and_then(|dto| match &dto.location {
        vibeterm_ipc::TaskLocation::Floating(label) => Some(label.clone()),
        _ => None,
    });
    let closed_worktree = prev_dto.and_then(|dto| dto.worktree);
    let tasks = state.tasks.clone();
    let term_ids = tokio::task::spawn_blocking(move || tasks.close(id))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("close_task:join:{e}"),
        })?
        .map_err(map_task_err)?;
    if let Some(ref br) = state.bridge {
        br.fleet.remove_task_runtime(id);
    }
    if let Some(label) = floating_label {
        if let Some(w) = app.get_webview_window(&label) {
            // WindowEvent::Destroyed 会发 floating_closed 并重建菜单,避免双发。
            let _ = w.close();
        } else {
            let _ = app.emit("floating_closed", &label);
            #[cfg(target_os = "macos")]
            if let Ok(menu) = crate::menu::build_menu(&app, crate::menu::current_menu_lang(&state))
            {
                let _ = app.set_menu(menu);
            }
        }
    }
    // 清掉相应 status detector 注册 — 全局 tick 任务随即不再 tick 它们
    if let Ok(mut map) = state.status_detectors.lock() {
        for tid in &term_ids {
            map.remove(tid);
        }
    }
    if !term_ids.is_empty() {
        let terminals = state.terminals.clone();
        let _ = tokio::task::spawn_blocking(move || {
            for tid in term_ids {
                if let Err(e) = terminals.close(tid) {
                    tracing::warn!(err = %e, terminal_id = %tid, "close_task: terminal close failed");
                }
            }
        })
        .await;
    }
    // 若该任务绑定的是外部受管 `~/.vibeterm/worktrees/...` 目录且无任何未提交业务改动,自动回收外部目录与已合并 `vt/*` 分支,防磁盘泄漏。
    if let Some(wt) = closed_worktree {
        crate::fleet::auto_cleanup_clean_external_worktree(&state, &wt).await;
    }
    emit_tasks_changed(&app, &state.tasks);
    // 关掉的任务可能是 Done(未看)→ 刷新 Dock 角标
    let app_badge = app.clone();
    let tasks_badge = state.tasks.clone();
    let _ = tokio::task::spawn_blocking(move || refresh_dock_badge(&app_badge, &tasks_badge)).await;
    Ok(())
}

/// 一键批量清理已完成(且无未提交改动)的子 Worker 任务及其外部 Worktree。
#[tauri::command]
pub(crate) async fn cleanup_done_workers(
    parent_id: Option<vibeterm_ipc::TaskId>,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<u32> {
    require_main_window(&window)?;
    let count = crate::fleet::cleanup_finished_workers_from_ui(&app, &state, parent_id).await;
    if count > 0 {
        emit_tasks_changed(&app, &state.tasks);
        let app_badge = app.clone();
        let tasks_badge = state.tasks.clone();
        let _ =
            tokio::task::spawn_blocking(move || refresh_dock_badge(&app_badge, &tasks_badge)).await;
    }
    Ok(count)
}

#[tauri::command]
pub(crate) async fn rename_task(
    id: vibeterm_ipc::TaskId,
    name: String,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<()> {
    require_main_window(&window)?;
    let tasks = state.tasks.clone();
    tokio::task::spawn_blocking(move || tasks.rename(id, name))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("rename_task:join:{e}"),
        })?
        .map_err(map_task_err)?;
    emit_tasks_changed(&app, &state.tasks);
    Ok(())
}

/// 切换 task 通知静音(持久化到 tasks.json).
#[tauri::command]
pub(crate) async fn set_task_notify_muted(
    id: vibeterm_ipc::TaskId,
    muted: bool,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<()> {
    require_main_window(&window)?;
    let tasks = state.tasks.clone();
    tokio::task::spawn_blocking(move || tasks.set_notify_muted(id, muted))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("set_task_notify_muted:join:{e}"),
        })?
        .map_err(map_task_err)?;
    emit_tasks_changed(&app, &state.tasks);
    Ok(())
}

/// 读 notify.toml.
#[tauri::command]
pub(crate) async fn get_notify_prefs(window: tauri::WebviewWindow) -> IpcResult<NotifyFile> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(NotifyFile::load)
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("get_notify_prefs:join:{e}"),
        })
}

/// 整体覆盖写 notify.toml. atomic_write 保证 reload 安全,并显式失效内存缓存。
#[tauri::command]
pub(crate) async fn save_notify_prefs(
    prefs: NotifyFile,
    window: tauri::WebviewWindow,
) -> IpcResult<()> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || {
        prefs.save().map_err(|e| {
            tracing::warn!(err = %e, "save_notify_prefs failed");
            IpcError::Unknown {
                trace_id: format!("save_notify_prefs:{e}"),
            }
        })?;
        crate::notify::invalidate_notify_prefs_cache();
        Ok(())
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("save_notify_prefs:join:{e}"),
    })?
}

/// 把插件的 `PermissionState` 显式映射为 TS 契约的固定字符串字面量,
/// 不依赖 `Debug`/`Display` 格式(否则 `Prompt` 会序列化成契约外的 "prompt").
/// wire 值严格落在 TS `NotifyPermissionState = "granted" | "denied" | "default"`.
pub(crate) fn permission_state_str(s: tauri_plugin_notification::PermissionState) -> &'static str {
    use tauri_plugin_notification::PermissionState;
    match s {
        PermissionState::Granted => "granted",
        PermissionState::Denied => "denied",
        // Prompt / PromptWithRationale = "尚未授权", 对应契约的 "default"
        PermissionState::Prompt | PermissionState::PromptWithRationale => "default",
    }
}

/// 查询系统通知权限. macOS 首次需要授权.
/// 返回 "granted" | "denied" | "default" (未问过).
#[tauri::command]
pub(crate) async fn notify_permission(
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> IpcResult<String> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_notification::NotificationExt;
        app.notification()
            .permission_state()
            .map(|s| permission_state_str(s).to_string())
            .map_err(|e| {
                tracing::warn!(err = %e, "notify_permission failed");
                IpcError::Unknown {
                    trace_id: format!("notify_permission:{e}"),
                }
            })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("notify_permission:join:{e}"),
    })?
}

/// 主动请求通知权限. macOS 第一次会弹系统授权对话框.
#[tauri::command]
pub(crate) async fn request_notify_permission(
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> IpcResult<String> {
    require_main_window(&window)?;
    tokio::task::spawn_blocking(move || {
        use tauri_plugin_notification::NotificationExt;
        app.notification()
            .request_permission()
            .map(|s| permission_state_str(s).to_string())
            .map_err(|e| {
                tracing::warn!(err = %e, "request_notify_permission failed");
                IpcError::Unknown {
                    trace_id: format!("request_notify_permission:{e}"),
                }
            })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("request_notify_permission:join:{e}"),
    })?
}

/// 声音预览/播放数据. bytes 为 base64 (避免 Vec<u8> 走 JSON 数字数组的 6× 膨胀).
#[derive(Debug, Clone, serde::Serialize, specta::Type)]
pub(crate) struct NotifySoundData {
    /// 音频 MIME (audio/aiff, audio/wav, audio/mpeg, audio/ogg, audio/mp4, ...).
    pub(crate) mime: String,
    /// 原始音频字节的 base64.
    pub(crate) base64: String,
}

#[tauri::command]
pub(crate) async fn reorder_tasks(
    order: Vec<vibeterm_ipc::TaskId>,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<()> {
    require_main_window(&window)?;
    let tasks = state.tasks.clone();
    tokio::task::spawn_blocking(move || tasks.reorder(order))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("reorder_tasks:join:{e}"),
        })?
        .map_err(map_task_err)?;
    emit_tasks_changed(&app, &state.tasks);
    Ok(())
}

#[tauri::command]
pub(crate) async fn set_active_task(
    id: vibeterm_ipc::TaskId,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<()> {
    require_main_window(&window)?;
    let tasks = state.tasks.clone();
    tokio::task::spawn_blocking(move || tasks.set_active_main(id))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("set_active_task:join:{e}"),
        })?
        .map_err(map_task_err)?;
    let _ = app.emit("active_task_changed", id);
    // 切换当前任务 → 重算各 task 聚合 status(切出的完成任务变 Done、切入的变 Idle)+ 刷新角标。
    emit_tasks_changed(&app, &state.tasks);
    let app_badge = app.clone();
    let tasks_badge = state.tasks.clone();
    let _ = tokio::task::spawn_blocking(move || refresh_dock_badge(&app_badge, &tasks_badge)).await;
    Ok(())
}

// 写回任务的分屏布局,仅主窗或该 task 自己的浮窗可调,emit tasks_changed 同步另一窗
#[tauri::command]
pub(crate) async fn set_task_split_tree(
    id: vibeterm_ipc::TaskId,
    tree: vibeterm_ipc::SplitNode,
    window: tauri::WebviewWindow,
    state: tauri::State<'_, AppState>,
    app: AppHandle,
) -> IpcResult<()> {
    require_task_access(&window, id)?;
    let tasks = state.tasks.clone();
    tokio::task::spawn_blocking(move || tasks.set_split_tree(id, tree))
        .await
        .map_err(|e| IpcError::Unknown {
            trace_id: format!("set_task_split_tree:join:{e}"),
        })?
        .map_err(map_task_err)?;
    emit_tasks_changed(&app, &state.tasks);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_display_name_handles_unix_windows_cjk_and_roots() {
        assert_eq!(folder_display_name("/Users/mt/dev/mall-api"), "mall-api");
        assert_eq!(folder_display_name("/Users/mt/dev/中文项目/"), "中文项目");
        assert_eq!(folder_display_name(r"C:\work\order-svc\"), "order-svc");
        assert_eq!(folder_display_name("/"), "/");
        assert_eq!(folder_display_name(r"C:\"), r"C:\");
    }

    #[test]
    fn pick_first_dropped_folder_skips_files_unc_and_picks_real_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let file_p = tmp.path().join("readme.md");
        std::fs::write(&file_p, b"hi").unwrap();
        let dir_p = tmp.path().join("my-service");
        std::fs::create_dir_all(&dir_p).unwrap();

        let only_files = vec![
            r"\\evil\share\dir".to_string(),
            file_p.to_string_lossy().into_owned(),
        ];
        assert_eq!(pick_first_dropped_folder(&only_files), None);

        let mixed = vec![
            file_p.to_string_lossy().into_owned(),
            dir_p.to_string_lossy().into_owned(),
        ];
        let picked = pick_first_dropped_folder(&mixed).expect("should pick my-service folder");
        assert_eq!(picked.name, "my-service");
        assert!(picked.path.ends_with("my-service"));
    }
}
