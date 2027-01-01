//! 窗口 IPC(浮窗/菜单语言/聚焦)、外部资源打开白名单、macOS vibrancy。
//! 从 main.rs 拆出(行为不变)。

use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use vibeterm_ipc::{IpcError, IpcResult, TaskLocation};

// build_menu / current_menu_lang 仅在 macOS 下定义(调用点都有 cfg 门),
// 导入不分门会在 Windows 上 E0432(v1.1.1 首次发版即栽于此)。
use crate::menu::MenuLang;
#[cfg(target_os = "macos")]
use crate::menu::{build_menu, current_menu_lang};
use crate::{
    emit_tasks_changed, parse_floating_task_id, refresh_dock_badge, require_main_window,
    require_task_access, AppState,
};

/// macOS:把 NSVisualEffectView underWindowBackground material 装到窗口下层。
/// WebView 设了 transparent → resize 时新扩展区域露出毛玻璃模糊层,
/// 看着像故意的视觉设计,而不是 lag 的死黑/死白。
/// 借鉴 Tabby `references/tabby/app/lib/window.ts:118` setVibrancy(macOSVibrancyType)。
#[cfg(target_os = "macos")]
pub(crate) fn apply_macos_vibrancy(window: &tauri::WebviewWindow) {
    use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};
    if let Err(e) = apply_vibrancy(
        window,
        NSVisualEffectMaterial::UnderWindowBackground,
        Some(NSVisualEffectState::Active),
        None,
    ) {
        tracing::warn!(err = %e, "apply_vibrancy failed");
    }
}

/// Windows WebView2 加固:禁用默认浏览器右键菜单与浏览器加速键(F5/Ctrl+R/Ctrl+P/Ctrl+G/Ctrl+F 等),
/// 防止 WebView2 劫持终端快捷键或弹出原生浏览器菜单。
#[cfg(target_os = "windows")]
pub(crate) fn harden_windows_webview(win: &tauri::WebviewWindow) {
    use webview2_com::Microsoft::Web::WebView2::Win32::ICoreWebView2Settings3;
    use windows_core::Interface;

    let label = win.label().to_string();
    if let Err(e) = win.with_webview(move |webview| {
        let controller = webview.controller();
        // SAFETY: controller 是当前窗口有效的 ICoreWebView2Controller COM 句柄,在 WebView2 UI 线程调用。
        unsafe {
            let Ok(core) = controller.CoreWebView2() else {
                tracing::warn!(window = %label, "WebView2 CoreWebView2() failed");
                return;
            };
            let Ok(settings) = core.Settings() else {
                tracing::warn!(window = %label, "WebView2 Settings() failed");
                return;
            };
            if let Err(err) = settings.SetAreDefaultContextMenusEnabled(false) {
                tracing::warn!(
                    window = %label,
                    err = ?err,
                    "SetAreDefaultContextMenusEnabled(false) failed"
                );
            }
            if let Ok(settings3) = settings.cast::<ICoreWebView2Settings3>() {
                if let Err(err) = settings3.SetAreBrowserAcceleratorKeysEnabled(false) {
                    tracing::warn!(
                        window = %label,
                        err = ?err,
                        "SetAreBrowserAcceleratorKeysEnabled(false) failed"
                    );
                }
            }
        }
    }) {
        tracing::warn!(err = %e, "harden_windows_webview: with_webview failed");
    }
}

// ============================
// IPC commands — Window
// ============================

#[tauri::command]
pub(crate) async fn open_floating(
    task_id: vibeterm_ipc::TaskId,
    window: tauri::WebviewWindow,
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> IpcResult<String> {
    require_main_window(&window)?;
    // 先校验 task_id 真实存在,避免为不存在的任务创建孤儿浮窗
    let task_exists = state
        .tasks
        .task_dto(task_id)
        .map_err(crate::map_task_err)?
        .is_some();
    if !task_exists {
        return Err(IpcError::NotFound {
            resource: "task".into(),
            id: task_id.to_string(),
        });
    }

    // 确定性 label:同 task 最多一个浮窗;已存在时直接聚焦复用而非重复创建
    let label = format!("floating-{task_id}");
    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.unminimize();
        let _ = existing.show();
        let _ = existing.set_focus();
        let _ = state
            .tasks
            .set_location(task_id, TaskLocation::Floating(label.clone()));
        emit_tasks_changed(&app, &state.tasks);
        return Ok(label);
    }

    let builder = WebviewWindowBuilder::new(
        &app,
        &label,
        WebviewUrl::App(format!("floating.html?taskId={task_id}").into()),
    )
    .title(format!("VibeTerm — Task {task_id}"))
    .inner_size(800.0, 600.0)
    .min_inner_size(480.0, 320.0)
    .background_color(tauri::window::Color(0x11, 0x11, 0x11, 0xff));
    #[cfg(target_os = "macos")]
    let builder = builder
        .title_bar_style(tauri::TitleBarStyle::Overlay)
        .hidden_title(true)
        .transparent(true);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.decorations(false);
    let float_win = builder.build().map_err(|e| IpcError::Unknown {
        trace_id: format!("window:{e}"),
    })?;
    #[cfg(target_os = "macos")]
    apply_macos_vibrancy(&float_win);
    #[cfg(target_os = "windows")]
    harden_windows_webview(&float_win);
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    let _ = float_win;
    let _ = state
        .tasks
        .set_location(task_id, TaskLocation::Floating(label.clone()));
    emit_tasks_changed(&app, &state.tasks);
    let _ = app.emit(
        "floating_opened",
        serde_json::json!({"label": label, "task_id": task_id}),
    );
    // rebuild menu(windows submenu 含动态浮窗列表)
    #[cfg(target_os = "macos")]
    if let Ok(menu) = build_menu(&app, current_menu_lang(&state)) {
        let _ = app.set_menu(menu);
    }
    Ok(label)
}

#[tauri::command]
pub(crate) async fn close_floating(
    label: String,
    window: tauri::WebviewWindow,
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> IpcResult<()> {
    let Some(task_id) = parse_floating_task_id(&label) else {
        return Err(IpcError::PermissionDenied {
            reason: format!("invalid floating window label: {label}"),
        });
    };
    require_task_access(&window, task_id)?;
    if let Some(w) = app.get_webview_window(&label) {
        // 统一由 WindowEvent::Destroyed 做 set_location(MainWorkspace) / floating_closed / 菜单重建,
        // 避免 close_floating 与窗口关闭事件各做一次产生双 emit。
        let _ = w.close();
        return Ok(());
    }
    // 兜底:若窗口已不存在但任务状态仍滞留 Floating,就地还原。
    let _ = state
        .tasks
        .set_location(task_id, TaskLocation::MainWorkspace);
    emit_tasks_changed(&app, &state.tasks);
    refresh_dock_badge(&app, &state.tasks);
    let _ = app.emit("floating_closed", &label);
    #[cfg(target_os = "macos")]
    if let Ok(menu) = build_menu(&app, current_menu_lang(&state)) {
        let _ = app.set_menu(menu);
    }
    Ok(())
}

// 前端 setLang() 触发 — 切换顶栏菜单语言并重建。非 macOS 上是 noop。
#[tauri::command]
pub(crate) async fn set_menu_lang(
    lang: String,
    window: tauri::WebviewWindow,
    app: AppHandle,
    state: tauri::State<'_, AppState>,
) -> IpcResult<()> {
    require_main_window(&window)?;
    let l = MenuLang::from_tag(&lang);
    if let Ok(mut g) = state.menu_lang.lock() {
        *g = l;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = &app;
        if let Ok(menu) = build_menu(&app, l) {
            let _ = app.set_menu(menu);
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (app, l);
    Ok(())
}

#[tauri::command]
pub(crate) async fn focus_window(
    label: String,
    window: tauri::WebviewWindow,
    app: AppHandle,
) -> IpcResult<()> {
    require_main_window(&window)?;
    if let Some(w) = app.get_webview_window(&label) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
    Ok(())
}

/// 浮窗允许通过 `invoke_global_action` 转发给主窗口的安全 UI 动作白名单。
/// 禁止转发破坏性或越权动作(如 `close_terminal` / `split_*` / `check_update`)。
pub(crate) fn is_allowed_global_action(action: &str) -> bool {
    matches!(
        action,
        "command_palette"
            | "open_settings"
            | "new_task"
            | "next_task"
            | "prev_task"
            | "jump_attention_task"
            | "jump_last_task"
            | "prompt_picker"
            | "switch_theme"
            | "open_shortcuts"
            | "open_tips"
    )
}

// 浮窗里按 Cmd+K 等全局快捷键时 → 通知主窗口 + 拉前台 + 触发该 action
// (浮窗内全局快捷键自动拉主窗口前台执行)
#[tauri::command]
pub(crate) async fn invoke_global_action(action: String, app: AppHandle) -> IpcResult<()> {
    if !is_allowed_global_action(&action) {
        return Err(IpcError::PermissionDenied {
            reason: format!("global action not allowed: {action}"),
        });
    }
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.unminimize();
        let _ = main.show();
        let _ = main.set_focus();
        let _ = app.emit_to(
            tauri::EventTarget::WebviewWindow {
                label: "main".into(),
            },
            "global_action",
            action,
        );
    }
    Ok(())
}

/// 判断是否为受信任的本地 http URL(严格 URL 解析,防 `http://localhost:80@evil.com` /
/// `http://localhost.evil.com` 等前缀或 userinfo 绕过)。
pub(crate) fn is_trusted_local_http(url: &str) -> bool {
    if url.chars().any(|c| c.is_control()) {
        return false;
    }
    let Ok(parsed) = tauri::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "http"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && matches!(parsed.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"))
}

/// 外部 URL 白名单校验:仅允许无控制字符的 `https://<host>` 或受信任本地 `http://localhost|127.0.0.1|[::1]`。
pub(crate) fn is_allowed_external_url(url: &str) -> bool {
    if is_trusted_local_http(url) {
        return true;
    }
    if url.chars().any(|c| c.is_control()) {
        return false;
    }
    let Ok(parsed) = tauri::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https" && parsed.host_str().is_some_and(|h| !h.is_empty())
}

/// 判断目录是否为 macOS package / bundle(`.app` / `.workflow` / `.pkg` 等)。
/// 这类目录在文件系统上是 `is_dir() == true`,但直接 `open_path` 会被 macOS 启动执行,
/// 必须像普通文件一样只 reveal 而不执行。非 macOS 恒返回 false,不误伤普通目录。
#[cfg(target_os = "macos")]
fn is_macos_package(path: &std::path::Path) -> bool {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        if matches!(
            ext.to_ascii_lowercase().as_str(),
            "app"
                | "workflow"
                | "action"
                | "prefpane"
                | "bundle"
                | "pkg"
                | "framework"
                | "plugin"
                | "xpc"
                | "kext"
                | "rtfd"
        ) {
            return true;
        }
    }
    if let Some(s) = path.to_str() {
        return objc2::rc::autoreleasepool(|_| {
            use objc2_foundation::{NSNumber, NSString, NSURLIsPackageKey, NSURL};
            let ns_path = NSString::from_str(s);
            let url = NSURL::fileURLWithPath(&ns_path);
            let mut val = None;
            // SAFETY: NSURLIsPackageKey 是有效的 Foundation 资源 key,对应值为 NSNumber(BOOL)。
            let ok =
                unsafe { url.getResourceValue_forKey_error(&mut val, NSURLIsPackageKey) }.is_ok();
            ok && val
                .and_then(|v| v.downcast::<NSNumber>().ok())
                .is_some_and(|n| n.boolValue())
        });
    }
    false
}

#[cfg(not(target_os = "macos"))]
fn is_macos_package(_path: &std::path::Path) -> bool {
    false
}

// Open URL via OS;white-list:仅 https:// + http://localhost|127.0.0.1|[::1]
#[cfg(target_os = "macos")]
pub(crate) fn open_url_safe(_app: &AppHandle, url: &str) {
    if is_allowed_external_url(url) {
        if let Err(e) = tauri_plugin_opener::open_url(url, None::<&str>) {
            tracing::warn!(url, err = %e, "open_url_safe failed");
        }
    } else {
        tracing::warn!(url, "rejected URL not in whitelist");
    }
}

#[cfg(test)]
pub(crate) fn chrono_label() -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{ms}-{seq}")
}

/// 剥离路径末尾单段 `:line` 或双段 `:line:col`(保留 Windows 盘符前缀如 `C:\...`)。
fn strip_line_col_suffix(s: &str) -> Option<&str> {
    fn strip_once(input: &str) -> Option<&str> {
        let (head, tail) = input.rsplit_once(':')?;
        if tail.is_empty() || !tail.bytes().all(|b| b.is_ascii_digit()) || head.len() <= 1 {
            return None;
        }
        Some(head)
    }
    let once = strip_once(s)?;
    Some(strip_once(once).unwrap_or(once))
}

/// 剥离 CLI 输出路径末尾的截断省略号(`...` 或 `…`)。
/// 注意仅匹配 3 个及以上连续点 `...`(不触碰 `..` 父目录段)。
fn strip_truncation_ellipsis(s: &str) -> Option<&str> {
    if let Some(stem) = s.strip_suffix('…') {
        return Some(stem);
    }
    if s.ends_with("...") {
        return Some(s.trim_end_matches('.'));
    }
    None
}

/// 将经 `expand_user_path` 展开的绝对路径做 UNC/设备拦截与 `canonicalize_clean`。
fn canonicalize_safe_expanded(expanded: &std::path::Path) -> Option<std::path::PathBuf> {
    let expanded_str = expanded.to_string_lossy();
    if expanded_str.contains('\0')
        || vibeterm_config::is_unc_or_device_path(&expanded_str)
        || !expanded.is_absolute()
    {
        return None;
    }
    let canon = vibeterm_config::canonicalize_clean(expanded).ok()?;
    if vibeterm_config::is_unc_or_device_path(&canon.to_string_lossy()) {
        return None;
    }
    Some(canon)
}

/// 解析被 CLI 以 `...`/`…` 截断的本地路径(如 `/Users/mt/dev/TeraHi...`):
/// 1. 若省略号紧跟路径分隔符(如 `/Users/mt/dev/...`),直接打开该已存在目录;
/// 2. 否则在已存在的父目录中按残缺前缀匹配(上限 2048 项防大目录卡顿):
///    - 唯一命中 1 项 → 直达该目标(目录打开文件夹、文件在文件管理器中定位);
///    - 命中多项(前缀歧义) → 回退打开父目录;
///    - 命中 0 项(如临时文件已被清理) → 若父目录非磁盘根目录(`/` 或 `C:\`)则回退打开父目录,
///      若父目录已是根目录则拒绝(避免无意义路径如 `/nonexistent...` 误开根目录)。
fn resolve_truncated_fs_path(stem_raw: &str) -> Option<std::path::PathBuf> {
    if stem_raw.is_empty() || vibeterm_config::is_unc_or_device_path(stem_raw) {
        return None;
    }
    let expanded = vibeterm_config::expand_user_path(stem_raw);
    let expanded_str = expanded.to_string_lossy();
    if expanded_str.contains('\0')
        || vibeterm_config::is_unc_or_device_path(&expanded_str)
        || !expanded.is_absolute()
    {
        return None;
    }
    if expanded_str.ends_with('/') || expanded_str.ends_with('\\') {
        return canonicalize_safe_expanded(&expanded);
    }
    let parent = expanded.parent()?;
    let prefix = expanded.file_name()?.to_str()?;
    if prefix.is_empty() || prefix == "." || prefix == ".." {
        return None;
    }
    let canon_parent = canonicalize_safe_expanded(parent)?;
    if !canon_parent.is_dir() {
        return None;
    }

    let entries = std::fs::read_dir(&canon_parent).ok()?;
    #[cfg(windows)]
    let prefix_lower = prefix.to_lowercase();
    let mut matched: Option<std::path::PathBuf> = None;
    let mut match_count = 0usize;

    for entry in entries.take(2048).flatten() {
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        #[cfg(windows)]
        let hits = name.to_lowercase().starts_with(&prefix_lower);
        #[cfg(not(windows))]
        let hits = name.starts_with(prefix);

        if hits {
            match_count += 1;
            if match_count == 1 {
                matched = Some(entry.path());
            } else {
                // 多个候选命中同一前缀 → 回退打开父目录让用户直接看到所有候选
                return Some(canon_parent);
            }
        }
    }

    if let Some(only) = matched {
        if let Some(canon_match) = canonicalize_safe_expanded(&only) {
            return Some(canon_match);
        }
    }

    canon_parent.parent().is_some().then_some(canon_parent)
}

/// 将编辑器深链 URI(`vscode://file/<abs>`、`cursor://file/<abs>`、`windsurf://file/<abs>`、`zed://file/<abs>`)
/// 归一化为本机 `file:///<abs>`,复用 `parse_local_file_uri` 的本地主机/UNC/NUL 校验闭环。
/// 拒绝双斜杠 `://file//server/share` 等远端/UNC 变体与非 `/file/` 子路径(如 `vscode://vscode.git/...`)。
fn normalize_editor_file_uri(trimmed: &str) -> Option<String> {
    const PREFIXES: &[&str] = &[
        "vscode://file",
        "vscode-insiders://file",
        "cursor://file",
        "windsurf://file",
        "zed://file",
    ];
    for prefix in PREFIXES {
        if trimmed.len() > prefix.len()
            && trimmed.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
        {
            let rest = &trimmed[prefix.len()..];
            if rest.starts_with('/') && !rest.starts_with("//") {
                return Some(format!("file://{rest}"));
            }
            return None;
        }
    }
    None
}

/// 校验并解析 `open_external` 的本地路径参数(支持本机 `file://` URI、受控编辑器 `://file/` URI、
/// 绝对/`~` 路径、`:line:col` 后缀以及末尾 `...`/`…` 截断路径的唯一前缀/父目录回退):
/// 先拒绝 NUL、远端 `file://` host 与 UNC/设备命名空间(防止 Windows 在 canonicalize 阶段触发 SMB 外连认证),
/// 再经 `vibeterm_config::expand_user_path` 统一展开 `~`/`~/`/`~\`,要求为绝对路径且真实存在。
pub(crate) fn resolve_external_fs_path(target: &str) -> Option<std::path::PathBuf> {
    let trimmed = target.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return None;
    }
    let editor_file_uri = normalize_editor_file_uri(trimmed);
    let effective = editor_file_uri.as_deref().unwrap_or(trimmed);
    let normalized =
        if effective.len() >= 7 && effective.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
            vibeterm_status::parse_local_file_uri(effective)?
        } else {
            effective.to_string()
        };
    let raw = normalized.trim();
    if raw.is_empty() || raw.contains('\0') || vibeterm_config::is_unc_or_device_path(raw) {
        return None;
    }

    let expanded = vibeterm_config::expand_user_path(raw);
    if let Some(canon) = canonicalize_safe_expanded(&expanded) {
        return Some(canon);
    }

    if let Some(without_loc) = strip_line_col_suffix(raw) {
        let expanded_loc = vibeterm_config::expand_user_path(without_loc);
        if let Some(canon) = canonicalize_safe_expanded(&expanded_loc) {
            return Some(canon);
        }
        if let Some(stem) = strip_truncation_ellipsis(without_loc) {
            return resolve_truncated_fs_path(stem);
        }
    }

    if let Some(stem) = strip_truncation_ellipsis(raw) {
        return resolve_truncated_fs_path(stem);
    }

    None
}

/// 从原始 target(含 `file://...#L42`、`#42:10`、`?line=42&column=10` 或末尾 `:42:10`)提取 1-based `(line, col)`。
pub(crate) fn extract_target_location(target: &str) -> (Option<u32>, Option<u32>) {
    let raw_trimmed = target.trim();
    let editor_uri = normalize_editor_file_uri(raw_trimmed);
    let trimmed = editor_uri.as_deref().unwrap_or(raw_trimmed);
    if trimmed.len() >= 7 && trimmed.as_bytes()[..7].eq_ignore_ascii_case(b"file://") {
        if let Some((_, frag)) = trimmed.split_once('#') {
            let first_part = frag.split('-').next().unwrap_or(frag);
            let clean = first_part
                .strip_prefix('L')
                .or_else(|| first_part.strip_prefix('l'))
                .unwrap_or(first_part);
            if let Some((l_str, c_str)) = clean
                .split_once('C')
                .or_else(|| clean.split_once('c'))
                .or_else(|| clean.split_once(':'))
            {
                if let Ok(line) = l_str.parse::<u32>() {
                    let col = c_str.parse::<u32>().ok().filter(|&c| c > 0);
                    if line > 0 {
                        return (Some(line), col);
                    }
                }
            } else if let Ok(line) = clean.parse::<u32>() {
                if line > 0 {
                    return (Some(line), None);
                }
            }
        }
        if let Some((_, query)) = trimmed.split('?').nth(1).map(|q| ("", q)) {
            let q = query.split('#').next().unwrap_or(query);
            let mut line = None;
            let mut col = None;
            for kv in q.split('&') {
                if let Some((k, v)) = kv.split_once('=') {
                    if k.eq_ignore_ascii_case("line") {
                        line = v.parse::<u32>().ok().filter(|&n| n > 0);
                    } else if k.eq_ignore_ascii_case("column") || k.eq_ignore_ascii_case("col") {
                        col = v.parse::<u32>().ok().filter(|&n| n > 0);
                    }
                }
            }
            if line.is_some() {
                return (line, col);
            }
        }
    }

    let path_part = trimmed.split(['?', '#']).next().unwrap_or(trimmed);
    if let Some((head, tail1)) = path_part.rsplit_once(':') {
        if !tail1.is_empty() && tail1.bytes().all(|b| b.is_ascii_digit()) && head.len() > 1 {
            if let Ok(n1) = tail1.parse::<u32>() {
                if let Some((head2, tail2)) = head.rsplit_once(':') {
                    if !tail2.is_empty()
                        && tail2.bytes().all(|b| b.is_ascii_digit())
                        && head2.len() > 1
                    {
                        if let Ok(n2) = tail2.parse::<u32>() {
                            if n2 > 0 {
                                return (Some(n2), (n1 > 0).then_some(n1));
                            }
                        }
                    }
                }
                if n1 > 0 {
                    return (Some(n1), None);
                }
            }
        }
    }
    (None, None)
}

/// 结合可选的终端实时 `cwd` 解析本地路径(支持相对路径、`./`、`../` 及 `git diff` 的 `a/...` / `b/...` 前缀)。
pub(crate) fn resolve_external_fs_path_with_cwd(
    target: &str,
    cwd: Option<&str>,
) -> Option<std::path::PathBuf> {
    if let Some(direct) = resolve_external_fs_path(target) {
        return Some(direct);
    }
    let cwd_raw = cwd?.trim();
    if cwd_raw.is_empty() {
        return None;
    }
    let trimmed = target.trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains("://")
        || vibeterm_config::is_unc_or_device_path(trimmed)
    {
        return None;
    }
    let canon_cwd = resolve_external_fs_path(cwd_raw)?;
    if !canon_cwd.is_dir() {
        return None;
    }

    let stripped = strip_line_col_suffix(trimmed).unwrap_or(trimmed);
    let mut candidates = vec![stripped];
    if let Some(git_rel) = stripped
        .strip_prefix("a/")
        .or_else(|| stripped.strip_prefix("b/"))
        .or_else(|| stripped.strip_prefix(r"a\"))
        .or_else(|| stripped.strip_prefix(r"b\"))
    {
        if !git_rel.is_empty() {
            candidates.push(git_rel);
        }
    }

    for rel in candidates {
        if rel.is_empty() || vibeterm_config::is_unc_or_device_path(rel) {
            continue;
        }
        let joined = canon_cwd.join(rel);
        if let Some(canon) = canonicalize_safe_expanded(&joined) {
            return Some(canon);
        }
        if let Some(stem) = strip_truncation_ellipsis(rel) {
            let joined_stem = canon_cwd.join(stem);
            if let Some(canon) = resolve_truncated_fs_path(&joined_stem.to_string_lossy()) {
                return Some(canon);
            }
        }
    }
    None
}

/// 判断文件在 `"system"` 默认关联模式下是否具有直接执行风险(脚本、二进制、安装包、macOS bundle 等)。
pub(crate) fn is_potentially_executable(path: &std::path::Path) -> bool {
    if is_macos_package(path) {
        return true;
    }
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let lower = ext.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "app"
                | "command"
                | "tool"
                | "workflow"
                | "action"
                | "pkg"
                | "dmg"
                | "sh"
                | "bash"
                | "zsh"
                | "fish"
                | "csh"
                | "ksh"
                | "exe"
                | "msi"
                | "bat"
                | "cmd"
                | "com"
                | "scr"
                | "pif"
                | "ps1"
                | "psm1"
                | "vbs"
                | "vbe"
                | "js"
                | "jse"
                | "wsf"
                | "wsh"
                | "hta"
                | "cpl"
                | "jar"
                | "py"
                | "rb"
                | "pl"
                | "bin"
                | "run"
                | "appimage"
                | "desktop"
        ) {
            return true;
        }
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if let Ok(meta) = std::fs::metadata(path) {
                if meta.permissions().mode() & 0o111 != 0 {
                    return true;
                }
            }
        }
    }
    false
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EditorKind {
    Vscode,
    Cursor,
    Windsurf,
    Zed,
    Xcode,
}

impl EditorKind {
    fn from_opt(s: Option<&str>) -> Option<Self> {
        match s?.trim().to_ascii_lowercase().as_str() {
            "vscode" => Some(Self::Vscode),
            "cursor" => Some(Self::Cursor),
            "windsurf" => Some(Self::Windsurf),
            "zed" => Some(Self::Zed),
            "xcode" => Some(Self::Xcode),
            _ => None,
        }
    }
}

fn find_editor_binary(kind: EditorKind) -> Option<std::path::PathBuf> {
    let bin_name = match kind {
        EditorKind::Vscode => "code",
        EditorKind::Cursor => "cursor",
        EditorKind::Windsurf => "windsurf",
        EditorKind::Zed => "zed",
        EditorKind::Xcode => "xed",
    };

    #[cfg(target_os = "macos")]
    {
        let mut mac_candidates: Vec<std::path::PathBuf> = Vec::new();
        let app_rel = match kind {
            EditorKind::Vscode => Some("Visual Studio Code.app/Contents/Resources/app/bin/code"),
            EditorKind::Cursor => Some("Cursor.app/Contents/Resources/app/bin/cursor"),
            EditorKind::Windsurf => Some("Windsurf.app/Contents/Resources/app/bin/windsurf"),
            EditorKind::Zed => Some("Zed.app/Contents/MacOS/cli"),
            EditorKind::Xcode => None,
        };
        if let Some(rel) = app_rel {
            mac_candidates.push(std::path::PathBuf::from("/Applications").join(rel));
            if let Some(home) = dirs::home_dir() {
                mac_candidates.push(home.join("Applications").join(rel));
            }
        }
        mac_candidates.push(std::path::PathBuf::from("/opt/homebrew/bin").join(bin_name));
        mac_candidates.push(std::path::PathBuf::from("/usr/local/bin").join(bin_name));
        if matches!(kind, EditorKind::Xcode) {
            mac_candidates.push(std::path::PathBuf::from("/usr/bin/xed"));
        }
        for c in mac_candidates {
            if c.is_file() {
                return Some(c);
            }
        }
    }

    #[cfg(target_os = "windows")]
    {
        if matches!(kind, EditorKind::Xcode) {
            return None;
        }
        let mut win_candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Ok(local) = std::env::var("LOCALAPPDATA") {
            let base = std::path::PathBuf::from(local).join("Programs");
            match kind {
                EditorKind::Vscode => {
                    win_candidates.push(base.join("Microsoft VS Code").join("Code.exe"))
                }
                EditorKind::Cursor => win_candidates.push(base.join("cursor").join("Cursor.exe")),
                EditorKind::Windsurf => {
                    win_candidates.push(base.join("Windsurf").join("Windsurf.exe"))
                }
                EditorKind::Zed => win_candidates.push(base.join("Zed").join("Zed.exe")),
                EditorKind::Xcode => {}
            }
        }
        for c in win_candidates {
            if c.is_file() {
                return Some(c);
            }
        }
        let search_path = crate::agent_ipc::build_windows_search_path();
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        if let Ok(found) = which::which_in(bin_name, Some(&search_path), &cwd) {
            return Some(found);
        }
    }

    which::which(bin_name).ok()
}

fn try_open_in_editor(
    kind: EditorKind,
    path: &std::path::Path,
    line: Option<u32>,
    col: Option<u32>,
) -> bool {
    let path_str = path.to_string_lossy();
    if path_str.starts_with('-') {
        return false;
    }
    let Some(bin) = find_editor_binary(kind) else {
        return false;
    };
    let mut cmd = std::process::Command::new(bin);
    cmd.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    match kind {
        EditorKind::Vscode | EditorKind::Cursor | EditorKind::Windsurf => {
            if let Some(l) = line {
                let loc = match col {
                    Some(c) => format!("{path_str}:{l}:{c}"),
                    None => format!("{path_str}:{l}"),
                };
                cmd.arg("--goto").arg(loc);
            } else {
                cmd.arg("--").arg(path.as_os_str());
            }
        }
        EditorKind::Zed => {
            if let Some(l) = line {
                let loc = match col {
                    Some(c) => format!("{path_str}:{l}:{c}"),
                    None => format!("{path_str}:{l}"),
                };
                cmd.arg(loc);
            } else {
                cmd.arg(path.as_os_str());
            }
        }
        EditorKind::Xcode => {
            if let Some(l) = line {
                cmd.arg("--line").arg(l.to_string());
            }
            cmd.arg(path.as_os_str());
        }
    }

    cmd.spawn().is_ok()
}

// ============================
// 打开外部资源(URL / 文件路径)
// ============================
//
// 单一 command:open_external,先判断是 URL 还是 fs path:
//   - URL 白名单:https:// / http://localhost / http://127.0.0.1 / http://[::1]
//   - 文件路径 / 本机 file:// URI(OSC 8 超链接):支持本机 file://、绝对/`~` 路径以及结合终端 `cwd` 的相对路径,
//     拒绝远端主机与 UNC/设备路径后 canonicalize 必须实际存在(含 `...`/`…` 截断路径回退)。
//     普通目录 → 系统文件管理器打开;普通文件默认在文件管理器中**定位**(reveal),
//     若用户显式选择了受白名单管控的外部编辑器(VS Code / Cursor / Windsurf / Zed / Xcode)则直接跳对应 `:line:col`,
//     未安装或失败自动回退 reveal;macOS package(.app 等)与可执行脚本/二进制一律强制只 reveal 不直接执行。
#[tauri::command]
pub(crate) async fn open_external(
    target: String,
    cwd: Option<String>,
    editor: Option<String>,
) -> IpcResult<()> {
    tokio::task::spawn_blocking(move || {
        if is_allowed_external_url(&target) {
            return tauri_plugin_opener::open_url(&target, None::<&str>).map_err(|e| {
                IpcError::Unknown {
                    trace_id: format!("open_external: {e}"),
                }
            });
        }
        let (line, col) = extract_target_location(&target);
        let Some(path) = resolve_external_fs_path_with_cwd(&target, cwd.as_deref()) else {
            tracing::warn!(target, "rejected open_external — not in whitelist");
            return Err(IpcError::PermissionDenied {
                reason: "target not in whitelist (need https / localhost / existing local fs path)"
                    .into(),
            });
        };
        if path.is_dir() && !is_macos_package(&path) {
            return tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| {
                IpcError::Unknown {
                    trace_id: format!("open_external: {e}"),
                }
            });
        }
        if !path.is_dir() && !is_macos_package(&path) {
            if let Some(kind) = EditorKind::from_opt(editor.as_deref()) {
                if try_open_in_editor(kind, &path, line, col) {
                    return Ok(());
                }
            } else if editor
                .as_deref()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("system"))
                && !is_potentially_executable(&path)
            {
                return tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| {
                    IpcError::Unknown {
                        trace_id: format!("open_external: {e}"),
                    }
                });
            }
        }
        tauri_plugin_opener::reveal_item_in_dir(&path).map_err(|e| IpcError::Unknown {
            trace_id: format!("open_external: {e}"),
        })
    })
    .await
    .map_err(|e| IpcError::Unknown {
        trace_id: format!("open_external:join:{e}"),
    })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_whitelist_rejects_userinfo_and_host_bypasses() {
        assert!(!is_trusted_local_http("http://localhost:80@evil.com/"));
        assert!(!is_trusted_local_http("http://127.0.0.1:@evil.com/"));
        assert!(!is_trusted_local_http("http://localhost.evil.com/"));
        assert!(!is_trusted_local_http("http://user@localhost/"));
        assert!(!is_trusted_local_http("http://:pass@127.0.0.1/"));
        assert!(!is_allowed_external_url("http://localhost:80@evil.com/"));
        assert!(!is_allowed_external_url("http://127.0.0.1:@evil.com/"));
        assert!(!is_allowed_external_url("http://localhost.evil.com/"));
        assert!(!is_allowed_external_url("https://example.com/\nfoo"));
        assert!(!is_allowed_external_url("https://"));
        assert!(!is_allowed_external_url("https:///"));
        assert!(!is_allowed_external_url("file:///etc/passwd"));
        assert!(!is_allowed_external_url("javascript:alert(1)"));
    }

    #[test]
    fn url_whitelist_allows_valid_local_and_https() {
        assert!(is_trusted_local_http("http://localhost:3000/foo"));
        assert!(is_trusted_local_http("http://127.0.0.1/bar"));
        assert!(is_trusted_local_http("http://[::1]:8080/baz"));
        assert!(is_allowed_external_url("http://localhost:3000/foo"));
        assert!(is_allowed_external_url("http://127.0.0.1/bar"));
        assert!(is_allowed_external_url("http://[::1]:8080/baz"));
        assert!(is_allowed_external_url("https://example.com"));
        assert!(is_allowed_external_url("https://example.com/path?a=1#h"));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn app_bundle_dir_classified_as_package_not_plain_folder() {
        let base = std::env::temp_dir().join(format!("vibeterm-pkg-test-{}", chrono_label()));
        let app_dir = base.join("Evil.app");
        let plain_dir = base.join("plain-folder");
        std::fs::create_dir_all(&app_dir).unwrap();
        std::fs::create_dir_all(&plain_dir).unwrap();

        assert!(app_dir.is_dir());
        assert!(is_macos_package(&app_dir));
        assert!(plain_dir.is_dir());
        assert!(!is_macos_package(&plain_dir));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn chrono_label_is_unique_across_fast_calls() {
        let a = chrono_label();
        let b = chrono_label();
        assert_ne!(a, b);
    }

    #[test]
    fn external_fs_path_rejects_unc_device_nul_and_relative() {
        assert!(resolve_external_fs_path(r"\\evil\share\file").is_none());
        assert!(resolve_external_fs_path("//evil/share/file").is_none());
        assert!(resolve_external_fs_path(r"\\?\C:\Windows").is_none());
        assert!(resolve_external_fs_path("/tmp/foo\0bar").is_none());
        assert!(resolve_external_fs_path("relative/path").is_none());
        assert!(resolve_external_fs_path("file://remote.example.invalid/etc/passwd").is_none());
        assert!(
            resolve_external_fs_path("/definitely_nonexistent_vibeterm_root_9999...").is_none()
        );
        assert!(resolve_external_fs_path("~").is_some());
    }

    #[test]
    fn external_fs_path_supports_local_file_uri_line_col_and_truncated_paths() {
        let base = std::env::temp_dir().join(format!("vibeterm-ext-path-{}", chrono_label()));
        let unique_dir = base.join("TeraHive");
        let ambig_a = base.join(" multi-a");
        let ambig_b = base.join(" multi-b");
        let sub_file = unique_dir.join("main file.rs");
        std::fs::create_dir_all(&unique_dir).unwrap();
        std::fs::create_dir_all(&ambig_a).unwrap();
        std::fs::create_dir_all(&ambig_b).unwrap();
        std::fs::write(&sub_file, "fn main() {}\n").unwrap();

        let canon_base = vibeterm_config::canonicalize_clean(&base).unwrap();
        let canon_unique = vibeterm_config::canonicalize_clean(&unique_dir).unwrap();
        let canon_file = vibeterm_config::canonicalize_clean(&sub_file).unwrap();

        // 1. `:line:col` 后缀自动剥离并定位真实文件
        let with_loc = format!("{}:42:10", sub_file.display());
        assert_eq!(
            resolve_external_fs_path(&with_loc),
            Some(canon_file.clone())
        );

        // 2. OSC 8 本机 `file://` URI(含 %20 空格编码 + #L42 fragment)与受控编辑器 `://file/` 深链
        let raw_file_slash = sub_file.to_string_lossy().replace('\\', "/");
        let encoded_path = raw_file_slash.replace(' ', "%20");
        let file_uri = if encoded_path.starts_with('/') {
            format!("file://localhost{encoded_path}#L42")
        } else {
            format!("file://localhost/{encoded_path}#L42")
        };
        assert_eq!(
            resolve_external_fs_path(&file_uri),
            Some(canon_file.clone())
        );

        let vscode_uri = if encoded_path.starts_with('/') {
            format!("vscode://file{encoded_path}:28:6")
        } else {
            format!("vscode://file/{encoded_path}:28:6")
        };
        assert_eq!(resolve_external_fs_path(&vscode_uri), Some(canon_file));
        assert_eq!(extract_target_location(&vscode_uri), (Some(28), Some(6)));
        assert_eq!(
            resolve_external_fs_path("vscode://file//evil-smb/share/secret.txt"),
            None
        );
        assert_eq!(
            resolve_external_fs_path("vscode://vscode.git/clone?url=https://evil.example"),
            None
        );

        // 3. `...` 与 `…` 截断路径:唯一前缀匹配直达 TeraHive
        let trunc_ascii = format!("{}/TeraHi...", base.display());
        let trunc_unicode = format!("{}/TeraHi…", base.display());
        assert_eq!(
            resolve_external_fs_path(&trunc_ascii),
            Some(canon_unique.clone())
        );
        assert_eq!(
            resolve_external_fs_path(&trunc_unicode),
            Some(canon_unique.clone())
        );

        // 4. 分隔符后直接 `...` (如 `/path/to/TeraHive/...`) 直接打开该目录
        let trunc_dir_slash = format!("{}/...", unique_dir.display());
        assert_eq!(
            resolve_external_fs_path(&trunc_dir_slash),
            Some(canon_unique.clone())
        );

        // 5. 多候选前缀歧义 → 回退打开已存在的父目录
        let trunc_ambig = format!("{}/ multi-...", base.display());
        assert_eq!(resolve_external_fs_path(&trunc_ambig), Some(canon_base));

        // 6. 非根已存在目录下的已删除/不存在子项截断 → 回退打开该非根父目录
        let trunc_deleted = format!("{}/deleted_temp_script...", unique_dir.display());
        assert_eq!(
            resolve_external_fs_path(&trunc_deleted),
            Some(canon_unique.clone())
        );

        // 7. 结合 cwd 的相对路径 + git diff `a/...` / `b/...` 前缀 + `:line:col` 提取
        assert_eq!(
            resolve_external_fs_path_with_cwd(
                "TeraHive/main file.rs:18:5",
                Some(&base.to_string_lossy()),
            ),
            Some(vibeterm_config::canonicalize_clean(&sub_file).unwrap())
        );
        assert_eq!(
            resolve_external_fs_path_with_cwd(
                "b/TeraHive/main file.rs:18",
                Some(&base.to_string_lossy()),
            ),
            Some(vibeterm_config::canonicalize_clean(&sub_file).unwrap())
        );
        assert_eq!(
            extract_target_location("file://localhost/Users/a/b.rs#L42C7"),
            (Some(42), Some(7))
        );
        assert_eq!(
            extract_target_location("C:\\Users\\alice\\main.rs:120:4"),
            (Some(120), Some(4))
        );
        assert!(is_potentially_executable(std::path::Path::new(
            "/tmp/run.sh"
        )));
        assert!(is_potentially_executable(std::path::Path::new(
            "C:\\a\\run.bat"
        )));
        assert!(!is_potentially_executable(&sub_file));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn global_action_allowlist_blocks_destructive_actions() {
        assert!(is_allowed_global_action("command_palette"));
        assert!(is_allowed_global_action("open_settings"));
        assert!(is_allowed_global_action("new_task"));
        assert!(is_allowed_global_action("prompt_picker"));
        assert!(is_allowed_global_action("switch_theme"));
        assert!(is_allowed_global_action("open_shortcuts"));
        assert!(!is_allowed_global_action("close_terminal"));
        assert!(!is_allowed_global_action("check_update"));
        assert!(!is_allowed_global_action("arbitrary_cmd"));
    }
}
