//! agent 嗅探 IPC:AI CLI 检测、claude/codex session/usage/blocks 查询与 resume 命令。
//! 全部只读,不写任何 agent 配置。

use vibeterm_ipc::IpcResult;

use crate::require_main_window;

// ============================
// IPC commands — AI CLI 检测
// ============================
#[derive(serde::Serialize, Clone, specta::Type)]
pub(crate) struct CliStatus {
    name: String,
    installed: bool,
    path: Option<String>,
}

#[cfg(any(unix, test))]
const POSIX_PATH_SCRIPT: &str = "printf '__VT_PATH_START__%s__VT_PATH_END__' \"$PATH\"";
#[cfg(any(unix, test))]
const FISH_PATH_SCRIPT: &str =
    "printf '__VT_PATH_START__%s__VT_PATH_END__' (string join : -- $PATH)";

/// 按 `$SHELL` basename 选择安全的 login shell 与 PATH 打印脚本:
///   - `fish` 用 `string join : -- $PATH`(直接 `"$PATH"` 会空格分隔破坏 PATH)
///   - 常见 POSIX shell(`zsh`/`bash`/`sh`/`dash`/`ksh`/`mksh`/`ash`)直接跑 POSIX 脚本
///   - 其它非 POSIX/未知 shell(`csh`/`tcsh`/`nu` 等)回退 `/bin/zsh`(或 `/bin/sh`)。
#[cfg(any(unix, test))]
pub(crate) fn resolve_login_shell_cmd(raw_shell: &str) -> (String, &'static str) {
    let base = std::path::Path::new(raw_shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    match base {
        "fish" => (raw_shell.to_string(), FISH_PATH_SCRIPT),
        "zsh" | "bash" | "sh" | "dash" | "ksh" | "mksh" | "ash" => {
            (raw_shell.to_string(), POSIX_PATH_SCRIPT)
        }
        _ => {
            let fallback = if std::path::Path::new("/bin/zsh").exists() {
                "/bin/zsh"
            } else {
                "/bin/sh"
            };
            (fallback.to_string(), POSIX_PATH_SCRIPT)
        }
    }
}

/// 从 login shell 读完整 PATH —— macOS GUI app(Dock/Launchpad 启动)的进程 PATH
/// 不含 ~/.zshrc/.zprofile 里加的目录(homebrew / npm global / nvm 等), 直接 which 会
/// 漏报 "未安装"。读 login shell 的 PATH 修正, 用唯一标记提取避免 rc 其它输出干扰。
/// Windows 无 $SHELL → 返回 None 即正确降级:GUI 进程的 PATH 来自注册表(系统+用户),
/// 不存在 macOS 的 PATH 丢失问题,npm 全局目录默认就在用户 PATH 里。
///
/// `-ilc` 会 source rc 文件,rc 里卡住(等输入 / 网络)会挂死调用方:stdin 接 null,
/// 独立进程组(`process_group(0)`)+ 3s 超时 —— 超时 `killpg` 整组杀掉并回收子进程,
/// 且超时分支不 `reader.join()`,绝不挂死调用方。
#[cfg(unix)]
pub(crate) fn login_shell_path() -> Option<String> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    const START: &str = "__VT_PATH_START__";
    const END: &str = "__VT_PATH_END__";
    let raw_shell = std::env::var("SHELL").ok()?;
    let (shell, script) = resolve_login_shell_cmd(&raw_shell);
    let mut cmd = Command::new(&shell);
    cmd.args(["-ilc", script])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .process_group(0);
    let mut child = cmd
        .spawn()
        .map_err(|e| tracing::warn!("login_shell_path: spawn {shell} failed: {e}"))
        .ok()?;
    // 独立线程读完 stdout(避免管道写满死锁),主线程带超时等结果。
    let mut stdout = child.stdout.take()?;
    let (tx, rx) = std::sync::mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stdout, &mut buf);
        let _ = tx.send(buf);
    });
    let out = match rx.recv_timeout(std::time::Duration::from_secs(3)) {
        Ok(buf) => buf,
        Err(_) => {
            tracing::warn!(
                "login_shell_path: {shell} -ilc timed out after 3s, killing process group"
            );
            let pid = child.id() as libc::pid_t;
            if pid > 1 {
                // SAFETY: child 经 process_group(0) 自成进程组,pid > 1 防止误杀 PID 0/1。
                unsafe {
                    libc::killpg(pid, libc::SIGKILL);
                }
            }
            let _ = child.kill();
            let _ = child.wait();
            // 超时分支不调用 reader.join():若孙进程继承了 stdout fd 未立刻退出,join 会挂死。
            return None;
        }
    };
    let _ = child.wait();
    let _ = reader.join();
    let s = String::from_utf8_lossy(&out);
    let a = s.find(START)? + START.len();
    let b = s[a..].find(END)? + a;
    let p = &s[a..b];
    // 校验 PATH 至少包含冒号分隔符,防止异常 shell 输出把 PATH 污染成单个无意义串。
    (!p.is_empty() && p.contains(':')).then(|| p.to_string())
}

#[cfg(all(not(unix), not(target_os = "windows")))]
pub(crate) fn login_shell_path() -> Option<String> {
    None
}

/// 等 `spawn_blocking` 任务完成;panic / 取消时记日志并降级为 `fallback`。
/// 数据读取类 IPC 失败降级为空值是预期行为,但 panic 是程序 bug,必须留日志而非静默吞掉。
pub(crate) async fn join_blocking_or<T>(
    handle: tokio::task::JoinHandle<T>,
    fallback: T,
    what: &str,
) -> T {
    handle.await.unwrap_or_else(|e| {
        tracing::warn!(task = what, error = %e, "spawn_blocking 任务异常, 降级为默认值");
        fallback
    })
}

/// 合并多段 Windows `;` 分隔 PATH 列表:去引号/空白、按大小写不敏感去重并保持优先级顺序。
#[cfg(any(target_os = "windows", test))]
pub(crate) fn merge_windows_path_entries(segments: &[String]) -> String {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for seg in segments {
        for raw in seg.split(';') {
            let trimmed = raw.trim().trim_matches('"').trim();
            if trimmed.is_empty() {
                continue;
            }
            let key = trimmed.to_ascii_lowercase();
            if seen.insert(key) {
                out.push(trimmed.to_string());
            }
        }
    }
    out.join(";")
}

/// Windows: 通过 `RegGetValueW(RRF_RT_REG_SZ)` 读取注册表字符串值(自动展开 `REG_EXPAND_SZ`)。
#[cfg(target_os = "windows")]
fn read_windows_reg_string(
    root: windows_sys::Win32::System::Registry::HKEY,
    subkey: &str,
    value_name: &str,
) -> Option<String> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{RegGetValueW, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ};

    let subkey_w: Vec<u16> = OsStr::new(subkey)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    let value_w: Vec<u16> = OsStr::new(value_name)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let flags = RRF_RT_REG_SZ | RRF_RT_REG_EXPAND_SZ;
    let mut byte_len: u32 = 0;
    // SAFETY: 宽字符串均以 NUL 结尾,pvdata 为空仅查询所需缓冲区长度。
    let status = unsafe {
        RegGetValueW(
            root,
            subkey_w.as_ptr(),
            value_w.as_ptr(),
            flags,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut byte_len,
        )
    };
    if (status != ERROR_SUCCESS && status != ERROR_MORE_DATA)
        || byte_len < 2
        || byte_len > 256 * 1024
    {
        return None;
    }
    let word_len = (byte_len as usize).div_ceil(2);
    let mut buf = vec![0u16; word_len];
    let mut out_bytes = (buf.len() * std::mem::size_of::<u16>()) as u32;
    // SAFETY: buf 可写容量为 out_bytes 字节,与传给 RegGetValueW 的大小严格一致。
    let status = unsafe {
        RegGetValueW(
            root,
            subkey_w.as_ptr(),
            value_w.as_ptr(),
            flags,
            std::ptr::null_mut(),
            buf.as_mut_ptr().cast(),
            &mut out_bytes,
        )
    };
    if status != ERROR_SUCCESS {
        return None;
    }
    let written = (out_bytes as usize / 2).min(buf.len());
    let slice = &buf[..written];
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    Some(String::from_utf16_lossy(&slice[..end]))
}

/// Windows: 组合注册表最新系统/用户 PATH + 进程 PATH + env.toml PATH + 常见用户 CLI 目录,
/// 避免用户安装 claude/codex 后未重启 VibeTerm 或安装器未广播 WM_SETTINGCHANGE 时误报未安装。
#[cfg(target_os = "windows")]
pub(crate) fn build_windows_search_path() -> String {
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};

    let mut segments: Vec<String> = Vec::new();
    if let Ok(envfile) = vibeterm_config::EnvFile::load() {
        for (k, v) in envfile.to_env_pairs() {
            if k.eq_ignore_ascii_case("PATH") && !v.trim().is_empty() {
                segments.push(v);
            }
        }
    }
    if let Some(user_path) = read_windows_reg_string(HKEY_CURRENT_USER, "Environment", "Path") {
        segments.push(user_path);
    }
    if let Some(sys_path) = read_windows_reg_string(
        HKEY_LOCAL_MACHINE,
        r"SYSTEM\CurrentControlSet\Control\Session Manager\Environment",
        "Path",
    ) {
        segments.push(sys_path);
    }
    if let Ok(proc_path) = std::env::var("PATH") {
        segments.push(proc_path);
    }
    if let Some(home) = dirs::home_dir() {
        segments.push(
            home.join(".local")
                .join("bin")
                .to_string_lossy()
                .into_owned(),
        );
        segments.push(
            home.join(".grok")
                .join("bin")
                .to_string_lossy()
                .into_owned(),
        );
        segments.push(
            home.join("scoop")
                .join("shims")
                .to_string_lossy()
                .into_owned(),
        );
        segments.push(
            home.join(".cargo")
                .join("bin")
                .to_string_lossy()
                .into_owned(),
        );
    }
    if let Ok(grok_home) = std::env::var("GROK_HOME") {
        let trimmed = grok_home.trim();
        if !trimmed.is_empty() {
            segments.push(
                std::path::PathBuf::from(trimmed)
                    .join("bin")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    if let Ok(appdata) = std::env::var("APPDATA") {
        let trimmed = appdata.trim();
        if !trimmed.is_empty() {
            segments.push(
                std::path::PathBuf::from(trimmed)
                    .join("npm")
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    merge_windows_path_entries(&segments)
}

/// Windows npm/scoop 等安装器常仅落 `<name>.ps1`(不在默认 `PATHEXT` 内,which 不会命中),
/// 作为 `which_in` 的兜底探测。
#[cfg(target_os = "windows")]
fn find_windows_ps1(name: &str, search_path: &str) -> Option<std::path::PathBuf> {
    let file_name = format!("{name}.ps1");
    for dir in search_path.split(';') {
        let dir = dir.trim();
        if dir.is_empty() {
            continue;
        }
        let candidate = std::path::Path::new(dir).join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(not(target_os = "windows"))]
fn find_unix_user_cli(name: &str, cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> = Vec::new();
    if let Ok(grok_home) = std::env::var("GROK_HOME") {
        let trimmed = grok_home.trim();
        if !trimmed.is_empty() {
            dirs.push(std::path::PathBuf::from(trimmed).join("bin"));
        }
    }
    if let Some(home) = dirs::home_dir() {
        dirs.push(home.join(".local").join("bin"));
        dirs.push(home.join(".grok").join("bin"));
    }
    let joined = std::env::join_paths(&dirs).ok()?;
    which::which_in(name, Some(&joined), cwd).ok()
}

/// 检测指定 AI CLI(`claude` / `codex` / `agy` / `grok`)是否在本机可用(兼容 GUI 启动 PATH、Windows `.ps1` shim 与用户级 `~/.local/bin`、`~/.grok/bin`)。
pub(crate) fn is_ai_cli_installed(target: &str) -> bool {
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    #[cfg(target_os = "windows")]
    {
        let search_path = build_windows_search_path();
        which::which_in(target, Some(&search_path), &cwd).is_ok()
            || find_windows_ps1(target, &search_path).is_some()
    }
    #[cfg(not(target_os = "windows"))]
    {
        which::which(target).is_ok()
            || find_unix_user_cli(target, &cwd).is_some()
            || login_shell_path()
                .and_then(|p| which::which_in(target, Some(&p), &cwd).ok())
                .is_some()
    }
}

fn detect_ai_clis_blocking() -> Vec<CliStatus> {
    // 深度适配的四家 AI CLI (claude / codex / agy / grok)
    let targets = ["claude", "codex", "agy", "grok"];
    let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));

    #[cfg(target_os = "windows")]
    {
        let search_path = build_windows_search_path();
        targets
            .iter()
            .map(|name| {
                let found = which::which_in(name, Some(&search_path), &cwd)
                    .ok()
                    .or_else(|| find_windows_ps1(name, &search_path));
                let path =
                    found.map(|p| vibeterm_config::strip_verbatim_drive(&p.to_string_lossy()));
                CliStatus {
                    name: (*name).to_string(),
                    installed: path.is_some(),
                    path,
                }
            })
            .collect()
    }

    #[cfg(not(target_os = "windows"))]
    {
        // login shell 的完整 PATH(GUI 启动时进程 PATH 不全);未命中时再兜底常见用户级 CLI 目录 (~/.local/bin, ~/.grok/bin).
        let path = login_shell_path();
        targets
            .iter()
            .map(|name| {
                let found = match &path {
                    Some(p) => which::which_in(name, Some(p), &cwd).ok(),
                    None => which::which(name).ok(),
                }
                .or_else(|| find_unix_user_cli(name, &cwd));
                let path = found.map(|p| p.to_string_lossy().into_owned());
                CliStatus {
                    name: (*name).to_string(),
                    installed: path.is_some(),
                    path,
                }
            })
            .collect()
    }
}

#[tauri::command]
pub(crate) async fn detect_ai_clis(window: tauri::WebviewWindow) -> IpcResult<Vec<CliStatus>> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(detect_ai_clis_blocking),
        Vec::new(),
        "detect_ai_clis",
    )
    .await)
}

/// Claude usage_cache.json 当前快照 — 前端启动时拉一次, 之后靠
/// `claude_usage_changed` 事件增量更新.
#[tauri::command]
pub(crate) async fn get_claude_usage_cache(
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::UsageCache>> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(vibeterm_agent_watch::claude::usage_cache::read_once),
        None,
        "get_claude_usage_cache",
    )
    .await)
}

/// Claude 当前活跃 session (mtime 最新的 jsonl). 前端启动拉一次, 之后靠
/// `claude_session_changed` 事件增量更新.
/// 注意 v2 实现是全局取最新 — v4 会改成按 cwd 过滤.
#[tauri::command]
pub(crate) async fn get_claude_session(
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::ClaudeSession>> {
    require_main_window(&window)?;
    // 文件 I/O 重 (扫多个 project dir + 最大 64MB jsonl), 走 spawn_blocking 不阻塞 tokio runtime.
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(vibeterm_agent_watch::claude::project::read_once),
        None,
        "get_claude_session",
    )
    .await)
}

#[tauri::command]
pub(crate) async fn get_codex_session(
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::CodexSnapshot>> {
    require_main_window(&window)?;
    // 文件 I/O 重 (扫近 3 天 rollout), 走 spawn_blocking 不阻塞 tokio runtime.
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(vibeterm_agent_watch::codex::session::read_once),
        None,
        "get_codex_session",
    )
    .await)
}

/// 按 cwd 查 Claude session — 精确到当前活跃终端的 cwd 而非全局最新.
#[tauri::command]
pub(crate) async fn get_claude_session_by_cwd(
    cwd: String,
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::ClaudeSession>> {
    require_main_window(&window)?;
    // 文件 I/O 重, 走 spawn_blocking 不阻塞 tokio runtime.
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(move || {
            vibeterm_agent_watch::claude::project::read_for_cwd(&cwd)
        }),
        None,
        "get_claude_session_by_cwd",
    )
    .await)
}

/// 按 cwd 查 Codex session — 同上.
#[tauri::command]
pub(crate) async fn get_codex_session_by_cwd(
    cwd: String,
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::CodexSnapshot>> {
    require_main_window(&window)?;
    // 文件 I/O 重 (扫近 3 天 rollout), 走 spawn_blocking 不阻塞 tokio runtime.
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(move || {
            vibeterm_agent_watch::codex::session::read_for_cwd(&cwd)
        }),
        None,
        "get_codex_session_by_cwd",
    )
    .await)
}

#[tauri::command]
pub(crate) async fn get_agy_session(
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::AgySession>> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(vibeterm_agent_watch::agy::read_once),
        None,
        "get_agy_session",
    )
    .await)
}

#[tauri::command]
pub(crate) async fn get_agy_session_by_cwd(
    cwd: String,
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::AgySession>> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(move || vibeterm_agent_watch::agy::read_for_cwd(&cwd)),
        None,
        "get_agy_session_by_cwd",
    )
    .await)
}

#[tauri::command]
pub(crate) async fn get_grok_session(
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::GrokSession>> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(vibeterm_agent_watch::grok::read_once),
        None,
        "get_grok_session",
    )
    .await)
}

#[tauri::command]
pub(crate) async fn get_grok_session_by_cwd(
    cwd: String,
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::GrokSession>> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(move || vibeterm_agent_watch::grok::read_for_cwd(&cwd)),
        None,
        "get_grok_session_by_cwd",
    )
    .await)
}

/// agent 会话恢复命令(Y1–Y3 的零侵入版)。
/// 🟢 只读嗅探 session_id(复用 read_for_cwd,不写任何 agent 配置、无 hook),据此构造 agent 原生
/// resume 命令字符串返回给前端。**不自动执行** —— 由用户在命令面板手动点"恢复 agent",
/// 前端再开一个新 pane 跑这条命令。无 cmux 那套签名审批信任模型(命令由 VibeTerm 内部构造 +
/// 用户手动触发,非外部进程提议,无需防伪)。
#[derive(serde::Serialize, specta::Type)]
pub(crate) struct ResumeInfo {
    agent: String,
    session_id: String,
    command: String,
}

/// session_id 格式断言:仅允许 1..=128 字符的 `[A-Za-z0-9_][A-Za-z0-9_-]*`(拒绝 `-` 开头防选项注入)。
/// 满足该字符集的字符串无需引号,在 POSIX sh/zsh/bash、PowerShell 与 cmd.exe 下均语义一致且零注入风险。
pub(crate) fn valid_session_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('-')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

#[tauri::command]
pub(crate) async fn agent_resume_command(
    cwd: String,
    agent_kind: Option<String>,
    window: tauri::WebviewWindow,
) -> IpcResult<Option<ResumeInfo>> {
    require_main_window(&window)?;
    let kind = agent_kind.unwrap_or_default();
    Ok(tokio::task::spawn_blocking(move || -> Option<ResumeInfo> {
        match kind.as_str() {
            "claude" => {
                let sid = vibeterm_agent_watch::claude::project::read_for_cwd(&cwd)?.session_id;
                if !valid_session_id(&sid) {
                    return None;
                }
                Some(ResumeInfo {
                    command: format!("claude --resume {sid}"),
                    agent: "claude".into(),
                    session_id: sid,
                })
            }
            "codex" => {
                let sid = vibeterm_agent_watch::codex::session::read_for_cwd(&cwd)?.session_id;
                if !valid_session_id(&sid) {
                    return None;
                }
                Some(ResumeInfo {
                    command: format!("codex resume {sid}"),
                    agent: "codex".into(),
                    session_id: sid,
                })
            }
            "agy" => {
                let sid = vibeterm_agent_watch::agy::read_for_cwd(&cwd)?.session_id;
                if !valid_session_id(&sid) {
                    return None;
                }
                Some(ResumeInfo {
                    command: format!("agy --conversation {sid}"),
                    agent: "agy".into(),
                    session_id: sid,
                })
            }
            "grok" => {
                let sid = vibeterm_agent_watch::grok::read_for_cwd(&cwd)?.session_id;
                if !valid_session_id(&sid) {
                    return None;
                }
                Some(ResumeInfo {
                    command: format!("grok --resume {sid}"),
                    agent: "grok".into(),
                    session_id: sid,
                })
            }
            _ => None,
        }
    })
    .await
    .unwrap_or_else(|e| {
        tracing::warn!(error = %e, "agent_resume_command blocking task panicked");
        None
    }))
}

/// 当前 cwd 对应的 Claude 5h 滚动块 (移植 ccusage `blocks.rs`).
#[tauri::command]
pub(crate) async fn get_claude_block_by_cwd(
    cwd: String,
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::claude::blocks::ActiveBlock>> {
    require_main_window(&window)?;
    // 文件 I/O 重 (read_to_string jsonl), 走 spawn_blocking 不阻塞 tokio runtime.
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(move || {
            vibeterm_agent_watch::claude::blocks::active_block_for_cwd(&cwd)
        }),
        None,
        "get_claude_block_by_cwd",
    )
    .await)
}

/// Codex 5h 滚动块 (本地按 token_count 事件算, 跟 Claude 同算法).
/// `cwd` 参数是 IPC 对称占位 — 实际 Codex 配额按账号算, 不按 cwd 过滤.
/// 文件 I/O 重 (扫多个 rollout), 走 `spawn_blocking` 不阻塞 tokio runtime.
#[tauri::command]
pub(crate) async fn get_codex_block_by_cwd(
    cwd: String,
    window: tauri::WebviewWindow,
) -> IpcResult<Option<vibeterm_agent_watch::claude::blocks::ActiveBlock>> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(move || {
            vibeterm_agent_watch::codex::blocks::active_block_for_cwd(&cwd)
        }),
        None,
        "get_codex_block_by_cwd",
    )
    .await)
}

/// 跨所有 Claude project 累加过去 24h 的 token 用量.
/// 文件 I/O + 行扫描重, 走 `spawn_blocking` 不阻塞 tokio runtime.
#[tauri::command]
pub(crate) async fn get_claude_tokens_today(window: tauri::WebviewWindow) -> IpcResult<u64> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(vibeterm_agent_watch::claude::project::total_tokens_last_24h),
        0,
        "get_claude_tokens_today",
    )
    .await)
}

/// Claude 当前订阅 plan (`Max 20x` / `Pro` / `Free` ...). 未登录返回 None.
/// 读 ~/.claude.json + 解析, 走 `spawn_blocking`.
#[tauri::command]
pub(crate) async fn get_claude_plan(window: tauri::WebviewWindow) -> IpcResult<Option<String>> {
    require_main_window(&window)?;
    Ok(join_blocking_or(
        tokio::task::spawn_blocking(vibeterm_agent_watch::claude::claude_config::plan_label),
        None,
        "get_claude_plan",
    )
    .await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn valid_session_id_rejects_flags_too_long_and_shell_chars() {
        assert!(valid_session_id("a1b2c3d4-e5f6-7890-abcd-ef0123456789"));
        assert!(valid_session_id("sess_01"));
        assert!(!valid_session_id(""));
        assert!(!valid_session_id("-flag"));
        assert!(!valid_session_id("--exec"));
        assert!(!valid_session_id("id;rm -rf /"));
        assert!(!valid_session_id("id with space"));
        assert!(!valid_session_id(&"a".repeat(129)));
        assert!(valid_session_id(&"a".repeat(128)));
    }

    #[test]
    fn resolve_login_shell_cmd_handles_fish_posix_and_non_posix() {
        let (sh, script) = resolve_login_shell_cmd("/opt/homebrew/bin/fish");
        assert_eq!(sh, "/opt/homebrew/bin/fish");
        assert!(script.contains("string join : -- $PATH"));

        let (sh, script) = resolve_login_shell_cmd("/bin/zsh");
        assert_eq!(sh, "/bin/zsh");
        assert_eq!(script, POSIX_PATH_SCRIPT);

        let (sh, script) = resolve_login_shell_cmd("/usr/local/bin/nu");
        assert!(sh == "/bin/zsh" || sh == "/bin/sh");
        assert_eq!(script, POSIX_PATH_SCRIPT);

        let (sh, script) = resolve_login_shell_cmd("/bin/tcsh");
        assert!(sh == "/bin/zsh" || sh == "/bin/sh");
        assert_eq!(script, POSIX_PATH_SCRIPT);
    }

    #[test]
    fn merge_windows_path_entries_dedups_case_insensitively_and_trims() {
        let merged = merge_windows_path_entries(&[
            r#" "C:\Users\Alice\.local\bin" ; ; C:\Users\Alice\AppData\Roaming\npm "#.into(),
            r"c:\users\alice\.local\bin;C:\Program Files\Git\cmd".into(),
        ]);
        assert_eq!(
            merged,
            r"C:\Users\Alice\.local\bin;C:\Users\Alice\AppData\Roaming\npm;C:\Program Files\Git\cmd"
        );
    }
}
