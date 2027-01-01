//! vibeterm-git — `git worktree` 薄封装(L1)
//!
//! 本 crate 只做四件事:
//!   1. `is_git_repo(path)`         — 判断路径是否在 git 工作树内
//!   2. `list_worktrees(repo_path)` — `git worktree list --porcelain`
//!   3. `add_worktree(...)`         — `git worktree add`
//!   4. `remove_worktree(...)`      — `git worktree remove`
//!   + `worktree_status(path)`      — branch / head / dirty / ahead / behind
//!
//! 设计:用 `tokio::process::Command` 调 `git` CLI(不引 gix/git2),
//!       理由:零编译依赖、行为跟用户终端 100% 一致、L1 阶段只读 porcelain 完全够。
//!
//! 错误统一为 `GitError`,所有路径用 `&Path`。

use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

/// `git diff` 输出字节上限(与上层截断阈值对齐),防止超大 diff 在 Rust 侧无限缓冲撑爆内存。
pub const MAX_DIFF_BYTES: usize = 2_000_000;

/// 单次 `git` 子进程硬超时,避免挂起的 git 进程永久阻塞轮询或 IPC。
const GIT_CMD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);

#[derive(Debug, Error)]
pub enum GitError {
    #[error("git binary not found in PATH")]
    GitNotFound,
    #[error("not a git repository: {0}")]
    NotARepo(PathBuf),
    #[error("git command failed: {0}")]
    CommandFailed(String),
    #[error("invalid argument: {0}")]
    InvalidArg(String),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("parse error: {0}")]
    Parse(String),
}

/// 一条 worktree 记录(`git worktree list --porcelain` 解析结果)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, specta::Type)]
pub struct WorktreeEntry {
    pub path: String,
    pub head: String,
    /// 如 `refs/heads/feature-x`;detached HEAD 时为 None
    pub branch: Option<String>,
    pub is_bare: bool,
    pub is_detached: bool,
    pub is_locked: bool,
}

/// 工作树状态(由 `git status --porcelain=v2 --branch` 解析)
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default, specta::Type)]
pub struct WorktreeStatus {
    pub branch: Option<String>,
    pub head: String,
    pub is_dirty: bool,
    pub ahead: u32,
    pub behind: u32,
    /// 已 stage 的文件数 (index 中变更)
    #[serde(default)]
    pub staged: u32,
    /// 已修改未 stage 的文件数 (worktree 变更)
    #[serde(default)]
    pub unstaged: u32,
    /// 未跟踪文件数
    #[serde(default)]
    pub untracked: u32,
    /// 当前工作树已修改/已暂存的相对文件路径列表(最多 64 条,仅宿主内部用于跨 Worktree 冲突雷达,不走前端 IPC 序列化)
    #[serde(skip)]
    pub changed_files: Vec<String>,
    /// 当前工作树未跟踪的相对文件路径列表(最多 64 条,供宿主判定是否仅含自动水合的 `.env*` 文件)
    #[serde(skip)]
    pub untracked_files: Vec<String>,
    /// 未跟踪文件数是否超过 64 条上限
    #[serde(skip)]
    pub untracked_overflow: bool,
}

/// 新建 worktree 时的分支策略(直接作为 IPC wire 类型:`{ mode, branch[, start_point] }`)
#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum BranchSpec {
    /// 用一个已存在的分支
    Existing { branch: String },
    /// 新建分支(从当前 HEAD)
    NewFromHead { branch: String },
    /// 新建分支(从指定 ref)
    NewFromRef { branch: String, start_point: String },
}

/// 判断 `path` 是否在 git 工作树内
pub async fn is_git_repo(path: &Path) -> Result<bool, GitError> {
    let out = run_git_ro(path, &["rev-parse", "--is-inside-work-tree"]).await;
    match out {
        Ok(s) => Ok(s.trim() == "true"),
        Err(GitError::CommandFailed(_)) => Ok(false),
        Err(e) => Err(e),
    }
}

/// 解析 `path` 所属的主仓库根目录(`git rev-parse --path-format=absolute --git-common-dir` 的 parent)。
/// 即使 `path` 在 linked worktree 内也能准确返回主仓库根;bare 或非标准布局回退 `--show-toplevel`。
pub async fn repo_common_root(path: &Path) -> Result<PathBuf, GitError> {
    if let Ok(common_out) = run_git_ro(
        path,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )
    .await
    {
        let common = PathBuf::from(common_out.trim());
        if common.file_name().and_then(|n| n.to_str()) == Some(".git") {
            if let Some(parent) = common.parent() {
                return Ok(parent.to_path_buf());
            }
        }
    }
    let out = run_git_ro(path, &["rev-parse", "--show-toplevel"]).await?;
    Ok(PathBuf::from(out.trim()))
}

/// `git worktree list --porcelain` 解析
pub async fn list_worktrees(repo_path: &Path) -> Result<Vec<WorktreeEntry>, GitError> {
    let out = run_git_ro(repo_path, &["worktree", "list", "--porcelain"]).await?;
    parse_worktree_porcelain(&out)
}

fn parse_worktree_porcelain(text: &str) -> Result<Vec<WorktreeEntry>, GitError> {
    let mut entries = Vec::new();
    let mut cur: Option<WorktreeEntry> = None;
    for line in text.lines() {
        if line.is_empty() {
            if let Some(e) = cur.take() {
                entries.push(e);
            }
            continue;
        }
        let (key, rest) = line.split_once(' ').unwrap_or((line, ""));
        match key {
            "worktree" => {
                if let Some(e) = cur.take() {
                    entries.push(e);
                }
                cur = Some(WorktreeEntry {
                    path: rest.to_string(),
                    head: String::new(),
                    branch: None,
                    is_bare: false,
                    is_detached: false,
                    is_locked: false,
                });
            }
            "HEAD" => {
                if let Some(e) = cur.as_mut() {
                    e.head = rest.to_string();
                }
            }
            "branch" => {
                if let Some(e) = cur.as_mut() {
                    e.branch = Some(rest.to_string());
                }
            }
            "bare" => {
                if let Some(e) = cur.as_mut() {
                    e.is_bare = true;
                }
            }
            "detached" => {
                if let Some(e) = cur.as_mut() {
                    e.is_detached = true;
                }
            }
            "locked" => {
                if let Some(e) = cur.as_mut() {
                    e.is_locked = true;
                }
            }
            _ => {}
        }
    }
    if let Some(e) = cur.take() {
        entries.push(e);
    }
    Ok(entries)
}

/// 拒绝以 `-` 开头的名称(branch / start_point),否则 git 会把它当作选项解析,
/// 形成参数级注入(如 `--upload-pack=...`)。`field` 用于错误信息。
fn reject_dash_prefix(field: &str, value: &str) -> Result<(), GitError> {
    if value.starts_with('-') {
        return Err(GitError::InvalidArg(format!(
            "{field} must not start with '-': {value:?}"
        )));
    }
    Ok(())
}

/// `git worktree add <new_path> <branch_spec>`
///
/// 返回新建 worktree 的 `WorktreeEntry`(通过随后 list 找到 path 匹配项)
pub async fn add_worktree(
    repo_path: &Path,
    new_path: &Path,
    spec: BranchSpec,
) -> Result<WorktreeEntry, GitError> {
    let new_path_s = new_path.to_string_lossy().to_string();
    // 拒绝以 '-' 开头的 branch/start_point,避免被 git 解析为选项(参数注入纵深防御)
    let mut args: Vec<String> = vec!["worktree".into(), "add".into()];
    match &spec {
        BranchSpec::Existing { branch } => {
            reject_dash_prefix("branch", branch)?;
            // "--" 之后的参数 git 一律视为操作数(path / commit-ish),不再当选项
            args.push("--".into());
            args.push(new_path_s.clone());
            args.push(branch.clone());
        }
        BranchSpec::NewFromHead { branch } => {
            reject_dash_prefix("branch", branch)?;
            args.push("-b".into());
            args.push(branch.clone());
            args.push("--".into());
            args.push(new_path_s.clone());
        }
        BranchSpec::NewFromRef {
            branch,
            start_point,
        } => {
            reject_dash_prefix("branch", branch)?;
            reject_dash_prefix("start_point", start_point)?;
            args.push("-b".into());
            args.push(branch.clone());
            args.push("--".into());
            args.push(new_path_s.clone());
            args.push(start_point.clone());
        }
    }
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_git(repo_path, &arg_refs).await?;

    // 找回这条新 worktree:相对路径按 repo_path 解析后再 canonicalize,处理 git 输出的绝对路径
    let resolved_new = if new_path.is_absolute() {
        new_path.to_path_buf()
    } else {
        repo_path.join(new_path)
    };
    let canon_new = std::fs::canonicalize(&resolved_new).unwrap_or(resolved_new);
    let list = list_worktrees(repo_path).await?;
    list.into_iter()
        .find(|e| {
            let p = std::fs::canonicalize(&e.path).unwrap_or_else(|_| PathBuf::from(&e.path));
            p == canon_new
        })
        .ok_or_else(|| GitError::Parse(format!("new worktree not found after add: {:?}", new_path)))
}

/// `git worktree remove [--force] <path>`
pub async fn remove_worktree(
    repo_path: &Path,
    worktree_path: &Path,
    force: bool,
) -> Result<(), GitError> {
    let p = worktree_path.to_string_lossy().to_string();
    // "--" 把路径与选项隔开,避免以 '-' 开头的路径被 git 当作选项
    let args: Vec<&str> = if force {
        vec!["worktree", "remove", "--force", "--", &p]
    } else {
        vec!["worktree", "remove", "--", &p]
    };
    run_git(repo_path, &args).await?;
    Ok(())
}

/// 清理已失效的 `.git/worktrees/*` 元数据记录(`git worktree prune`)。
pub async fn prune_worktrees(repo_path: &Path) -> Result<(), GitError> {
    run_git(repo_path, &["worktree", "prune"]).await?;
    Ok(())
}

/// 是否为受保护的常见主干分支名(拒绝由自动清理逻辑删除)。
pub fn is_protected_branch_name(branch: &str) -> bool {
    matches!(
        branch.trim(),
        "main" | "master" | "develop" | "dev" | "trunk" | "production" | "release"
    )
}

/// 删除本地分支(`git branch -d/-D -- <branch>`);硬性拒绝 `-` 前缀选项注入与主干保护分支。
pub async fn delete_local_branch(
    repo_path: &Path,
    branch: &str,
    force: bool,
) -> Result<(), GitError> {
    let b = branch.trim();
    if b.is_empty() {
        return Err(GitError::InvalidArg("branch must not be empty".into()));
    }
    reject_dash_prefix("branch", b)?;
    if is_protected_branch_name(b) {
        return Err(GitError::InvalidArg(format!(
            "refusing to delete protected branch: {b:?}"
        )));
    }
    let flag = if force { "-D" } else { "-d" };
    run_git(repo_path, &["branch", flag, "--", b]).await?;
    Ok(())
}

/// 当前工作树状态(branch / head / dirty / ahead / behind)
pub async fn worktree_status(worktree_path: &Path) -> Result<WorktreeStatus, GitError> {
    // porcelain=v2 + --branch:第一行是 `# branch.head ...`,后续是 `# branch.ab +N -M`,然后是变更项
    let out = run_git_ro(worktree_path, &["status", "--porcelain=v2", "--branch"]).await?;
    parse_status_porcelain_v2(&out)
}

fn parse_status_porcelain_v2(text: &str) -> Result<WorktreeStatus, GitError> {
    let mut st = WorktreeStatus::default();
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("# branch.head ") {
            if rest != "(detached)" {
                st.branch = Some(rest.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("# branch.oid ") {
            st.head = rest.to_string();
        } else if let Some(rest) = line.strip_prefix("# branch.ab ") {
            // 形如 "+1 -2"
            let mut it = rest.split_whitespace();
            if let (Some(a), Some(b)) = (it.next(), it.next()) {
                st.ahead = a.trim_start_matches('+').parse().unwrap_or(0);
                st.behind = b.trim_start_matches('-').parse().unwrap_or(0);
            }
        } else if !line.starts_with('#') && !line.trim().is_empty() {
            // 任何非 header 非空行 = 有变更
            st.is_dirty = true;
            // porcelain v2 行格式:
            //   "1 XY ..." — ordinary tracked file (index status X, worktree status Y)
            //   "2 XY ..." — renamed/copied
            //   "u XY ..." — unmerged
            //   "? ..."    — untracked
            //   "! ..."    — ignored (默认不显)
            let bytes = line.as_bytes();
            match bytes.first() {
                Some(b'?') => {
                    st.untracked = st.untracked.saturating_add(1);
                    if let Some(p) = line.strip_prefix("? ") {
                        if st.untracked_files.len() < 64 {
                            push_unique_path(&mut st.untracked_files, p);
                        } else {
                            st.untracked_overflow = true;
                        }
                    }
                }
                Some(b'1') | Some(b'2') | Some(b'u') => {
                    // bytes[2..4] = "XY" — X 是 index, Y 是 worktree. 任一非 '.' / 空 即对应区有改动
                    if let (Some(&x), Some(&y)) = (bytes.get(2), bytes.get(3)) {
                        if x != b'.' && x != b' ' {
                            st.staged = st.staged.saturating_add(1);
                        }
                        if y != b'.' && y != b' ' {
                            st.unstaged = st.unstaged.saturating_add(1);
                        }
                    }
                    match bytes.first() {
                        Some(b'1') => {
                            if let Some(p) = line.splitn(9, ' ').nth(8) {
                                push_unique_path(&mut st.changed_files, p);
                            }
                        }
                        Some(b'2') => {
                            if let Some(rest) = line.splitn(10, ' ').nth(9) {
                                for seg in rest.split('\t') {
                                    push_unique_path(&mut st.changed_files, seg);
                                }
                            }
                        }
                        Some(b'u') => {
                            if let Some(p) = line.splitn(11, ' ').nth(10) {
                                push_unique_path(&mut st.changed_files, p);
                            }
                        }
                        _ => {}
                    }
                }
                _ => {}
            }
        }
    }
    Ok(st)
}

fn push_unique_path(out: &mut Vec<String>, raw: &str) {
    const CAP: usize = 64;
    if out.len() >= CAP {
        return;
    }
    let clean = raw.trim().trim_matches('"');
    if !clean.is_empty() && !out.iter().any(|existing| existing == clean) {
        out.push(clean.to_string());
    }
}

/// stash 数量 (`git stash list | wc -l`). 没 stash 返回 0; 命令失败返回 Err.
pub async fn stash_count(repo_path: &Path) -> Result<u32, GitError> {
    let out = run_git_ro(repo_path, &["stash", "list"]).await?;
    Ok(out.lines().filter(|l| !l.trim().is_empty()).count() as u32)
}

/// 列出仓库所有本地分支(refs/heads/<name>),供 UI autocomplete
pub async fn list_local_branches(repo_path: &Path) -> Result<Vec<String>, GitError> {
    let out = run_git_ro(
        repo_path,
        &["for-each-ref", "--format=%(refname:short)", "refs/heads/"],
    )
    .await?;
    Ok(out
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect())
}

/// diff 的三个来源(对照 cmux diff-viewer 的 unstaged/staged/branch;**不含** agent-turn,那需 hook)。
#[derive(Debug, Clone)]
pub enum DiffSource {
    /// 工作树 vs 暂存区(`git diff`)
    Unstaged,
    /// 暂存区 vs HEAD(`git diff --cached`)
    Staged,
    /// 工作树 vs 某个基准 ref(`git diff <ref>`)—— 看相对 base 分支的全部分歧(含未提交)
    VsRef(String),
}

/// 生成 unified diff 文本(`--no-color --no-ext-diff --no-textconv`,前端自行解析渲染)。
/// 禁用外部 diff / textconv 防止恶意仓库配置执行任意命令;stdout 限额读取避免内存膨胀。
/// 返回 `(text, truncated)` — `truncated` 基于原始字节流超限判定,不受非法 UTF-8 替换膨胀干扰。
pub async fn diff(worktree_path: &Path, source: &DiffSource) -> Result<(String, bool), GitError> {
    let mut args: Vec<String> = vec![
        "diff".into(),
        "--no-color".into(),
        "--no-ext-diff".into(),
        "--no-textconv".into(),
    ];
    match source {
        DiffSource::Unstaged => {}
        DiffSource::Staged => args.push("--cached".into()),
        DiffSource::VsRef(r) => {
            reject_dash_prefix("ref", r)?;
            args.push(r.clone());
        }
    }
    // "--" 隔开,避免任何后续被当选项
    args.push("--".into());
    let arg_refs: Vec<&str> = args.iter().map(String::as_str).collect();
    run_git_bounded(worktree_path, &arg_refs, MAX_DIFF_BYTES).await
}

/// 推断默认基准分支:依次试 `origin/HEAD` 指向、`main`、`master`、`develop`。找不到返回 None。
/// 给 VsRef diff 当默认 base。
pub async fn default_base_ref(worktree_path: &Path) -> Option<String> {
    // origin/HEAD → 形如 "refs/remotes/origin/main"
    if let Ok(s) = run_git_ro(
        worktree_path,
        &["symbolic-ref", "--quiet", "refs/remotes/origin/HEAD"],
    )
    .await
    {
        if let Some(name) = s.trim().strip_prefix("refs/remotes/origin/") {
            if !name.is_empty() {
                return Some(format!("origin/{name}"));
            }
        }
    }
    for cand in ["main", "master", "develop"] {
        if run_git_ro(worktree_path, &["rev-parse", "--verify", "--quiet", cand])
            .await
            .is_ok()
        {
            return Some(cand.to_string());
        }
    }
    None
}

// ---- 内部 ----

async fn run_git_ro(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    run_git_impl(cwd, args, true).await
}

async fn run_git(cwd: &Path, args: &[&str]) -> Result<String, GitError> {
    run_git_impl(cwd, args, false).await
}

fn apply_no_window(cmd: &mut Command) {
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW: 防止 Windows GUI 进程后台跑 git 时闪烁控制台黑框。
        cmd.creation_flags(0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

async fn run_git_impl(cwd: &Path, args: &[&str], read_only: bool) -> Result<String, GitError> {
    let mut cmd = Command::new("git");
    apply_no_window(&mut cmd);
    if read_only {
        cmd.arg("--no-optional-locks");
    }
    // 强制禁用仓库级 core.fsmonitor,防止不可信仓库配置通过 git status/diff 触发任意外部程序执行。
    cmd.args(["-c", "core.fsmonitor=false"])
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            GitError::GitNotFound
        } else {
            GitError::Io(e)
        }
    })?;

    let output = tokio::time::timeout(GIT_CMD_TIMEOUT, child.wait_with_output())
        .await
        .map_err(|_| {
            GitError::CommandFailed(format!(
                "git {} (cwd={:?}): timed out after {}s",
                args.join(" "),
                cwd,
                GIT_CMD_TIMEOUT.as_secs()
            ))
        })?
        .map_err(GitError::Io)?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GitError::CommandFailed(format!(
            "git {} (cwd={:?}): {}",
            args.join(" "),
            cwd,
            stderr
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// 裁掉 `out_buf` 截断尾部可能残留的不完整 UTF-8 尾字节序列(最多 3 字节),避免凭空造出替换字符。
fn trim_incomplete_utf8_tail(buf: &[u8]) -> &[u8] {
    let len = buf.len();
    let check_start = len.saturating_sub(3);
    for i in (check_start..len).rev() {
        let b = buf[i];
        // ASCII 或多字节首字节
        if b & 0b1000_0000 == 0 {
            return buf;
        }
        if b & 0b1100_0000 != 0b1000_0000 {
            let expected = if b & 0b1110_0000 == 0b1100_0000 {
                2
            } else if b & 0b1111_0000 == 0b1110_0000 {
                3
            } else if b & 0b1111_1000 == 0b1111_0000 {
                4
            } else {
                return buf;
            };
            if len - i < expected {
                return &buf[..i];
            }
            return buf;
        }
    }
    buf
}

/// 带 stdout 字节上限的 git 执行器(只读):最多读 `max_bytes + 1` 字节,
/// 超限立即 kill 子进程并回收,返回 `(text, truncated)`。超时或提前退出时自动 abort stderr 排空任务。
async fn run_git_bounded(
    cwd: &Path,
    args: &[&str],
    max_bytes: usize,
) -> Result<(String, bool), GitError> {
    let mut cmd = Command::new("git");
    apply_no_window(&mut cmd);
    let mut child = cmd
        .args(["--no-optional-locks", "-c", "core.fsmonitor=false"])
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                GitError::GitNotFound
            } else {
                GitError::Io(e)
            }
        })?;

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| GitError::Io(std::io::Error::other("missing git stdout pipe")))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| GitError::Io(std::io::Error::other("missing git stderr pipe")))?;

    let limit = max_bytes.saturating_add(1) as u64;
    let work = async {
        // 并发排空 stderr(限 64KB),避免 stdout/stderr 双管写满死锁;
        // AbortOnDrop 保证超时 / 截断 / 错误路径都会 abort 后台任务不泄漏。
        let mut err_task = AbortOnDrop(tokio::spawn(async move {
            let mut buf = Vec::new();
            let _ = stderr.take(64 * 1024).read_to_end(&mut buf).await;
            buf
        }));

        let mut out_buf = Vec::new();
        stdout.take(limit).read_to_end(&mut out_buf).await?;

        if out_buf.len() > max_bytes {
            let _ = child.kill().await;
            let _ = child.wait().await;
            out_buf.truncate(max_bytes);
            let slice = trim_incomplete_utf8_tail(&out_buf);
            return Ok((String::from_utf8_lossy(slice).into_owned(), true));
        }

        let status = child.wait().await?;
        let err_buf = (&mut err_task.0).await.unwrap_or_default();
        if !status.success() {
            let stderr_s = String::from_utf8_lossy(&err_buf).trim().to_string();
            return Err(GitError::CommandFailed(format!(
                "git {} (cwd={:?}): {}",
                args.join(" "),
                cwd,
                stderr_s
            )));
        }
        Ok((String::from_utf8_lossy(&out_buf).into_owned(), false))
    };

    tokio::time::timeout(GIT_CMD_TIMEOUT, work)
        .await
        .map_err(|_| {
            GitError::CommandFailed(format!(
                "git {} (cwd={:?}): timed out after {}s",
                args.join(" "),
                cwd,
                GIT_CMD_TIMEOUT.as_secs()
            ))
        })?
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    #[test]
    fn worktree_porcelain_basic() {
        let s = "\
worktree /repo/main
HEAD abc123
branch refs/heads/main

worktree /repo/.worktrees/feat
HEAD def456
branch refs/heads/feat

worktree /repo/.worktrees/detached
HEAD 0123abc
detached
";
        let r = parse_worktree_porcelain(s).unwrap();
        assert_eq!(r.len(), 3);
        assert_eq!(r[0].path, "/repo/main");
        assert_eq!(r[0].branch.as_deref(), Some("refs/heads/main"));
        assert_eq!(r[1].path, "/repo/.worktrees/feat");
        assert!(r[2].is_detached);
        assert_eq!(r[2].branch, None);
    }

    #[test]
    fn worktree_porcelain_with_locked() {
        let s = "\
worktree /a
HEAD abc
branch refs/heads/x
locked

worktree /b
HEAD def
bare
";
        let r = parse_worktree_porcelain(s).unwrap();
        assert_eq!(r.len(), 2);
        assert!(r[0].is_locked);
        assert!(r[1].is_bare);
    }

    #[test]
    fn status_porcelain_clean() {
        let s = "\
# branch.oid abc123def
# branch.head main
# branch.upstream origin/main
# branch.ab +0 -0
";
        let st = parse_status_porcelain_v2(s).unwrap();
        assert_eq!(st.branch.as_deref(), Some("main"));
        assert_eq!(st.head, "abc123def");
        assert_eq!(st.ahead, 0);
        assert_eq!(st.behind, 0);
        assert!(!st.is_dirty);
    }

    #[test]
    fn status_porcelain_dirty_ahead_behind() {
        let s = "\
# branch.oid abc123def
# branch.head feat-x
# branch.upstream origin/feat-x
# branch.ab +2 -1
1 .M N... 100644 100644 100644 abc abc src/foo.rs
? unknown.txt
";
        let st = parse_status_porcelain_v2(s).unwrap();
        assert_eq!(st.branch.as_deref(), Some("feat-x"));
        assert_eq!(st.ahead, 2);
        assert_eq!(st.behind, 1);
        assert!(st.is_dirty);
        assert_eq!(st.changed_files, vec!["src/foo.rs".to_string()]);
        assert_eq!(st.untracked_files, vec!["unknown.txt".to_string()]);
        assert!(!st.untracked_overflow);
    }

    #[test]
    fn status_porcelain_detached() {
        let s = "\
# branch.oid abc123def
# branch.head (detached)
";
        let st = parse_status_porcelain_v2(s).unwrap();
        assert_eq!(st.branch, None);
        assert_eq!(st.head, "abc123def");
        assert!(!st.is_dirty);
    }

    #[test]
    fn protected_branch_guard_blocks_primary_branches() {
        for b in [
            "main",
            "master",
            "develop",
            "dev",
            "trunk",
            "production",
            "release",
        ] {
            assert!(is_protected_branch_name(b), "{b} must be protected");
        }
        assert!(!is_protected_branch_name("vt/worker-1"));
        assert!(!is_protected_branch_name("feat/auth-fix"));
    }
}
