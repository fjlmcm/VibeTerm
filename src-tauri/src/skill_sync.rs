//! 全局 AI Agent `vibeterm` Skill 托管与清理(`~/.claude`、`~/.codex`、`~/.agents`、`~/.gemini/config`、`~/.grok`)。
//!
//! 设计不变量:
//!   1. **渐进加载、极低开销**: 仅写入 1 份 ~35 行精炼工具手册, 日常常驻上下文仅 2 行 `description`(~35 tokens),
//!      不重复任何通用编程说教, 不触碰用户业务 Git 仓库与 shell dotfiles。
//!   2. **跨 4 大 CLI 严格 Schema 兼容**:
//!      - YAML frontmatter 仅使用 `name`、`description`、`metadata` 三个公认白名单字段(通过 `codex-cli 0.180+` 严格校验);
//!      - `description` 字符串内绝不含 `<` 或 `>` 尖括号;
//!      - 跨平台统一强制使用 `\n` (LF) 换行符落盘(Windows 下亦不写 `\r\n`)。
//!   3. **所有权守卫与无损可逆**:
//!      - 仅当目标文件不存在、或现有文件包含 `managed-by: vibeterm` 标记时才更新, 绝不覆盖用户自写同名 Skill;
//!      - 严禁跟随任何符号链接(`symlink_metadata` 校验);
//!      - 内容相同时幂等跳过(0 冗余磁盘写);
//!      - 用户在设置中关闭 `agent_bridge` 时, 精准删除本模块托管的 `SKILL.md` 并在目录为空时清理 `vibeterm/` 目录。

use std::path::{Path, PathBuf};

const SKILL_DIR_NAME: &str = "vibeterm";
const SKILL_FILE_NAME: &str = "SKILL.md";
const MANAGED_MARKER: &str = "managed-by: vibeterm";
const MAX_EXISTING_SKILL_BYTES: u64 = 64 * 1024;

/// 生成当前版本的标准 `vibeterm/SKILL.md` 内容(严格 `\n` LF 换行)。
pub(crate) fn rendered_skill_md() -> String {
    let ver = env!("CARGO_PKG_VERSION");
    format!(
        concat!(
            "---\n",
            "name: vibeterm\n",
            "description: >-\n",
            "  Communicate with, inspect, or orchestrate parallel AI worker tasks inside VibeTerm using the vibeterm CLI. Use when the user asks to talk to another window or task by name or ID, check another task's status or git diff, or spawn and coordinate a multi-agent worker fleet across git worktrees. Prefer vibeterm over built-in cross-session messaging when targeting VibeTerm tasks.\n",
            "metadata:\n",
            "  managed-by: vibeterm\n",
            "  version: \"{ver}\"\n",
            "---\n\n",
            "# VibeTerm Cross-Task & Fleet CLI\n\n",
            "Active **only** when `VIBETERM_BRIDGE_ADDR` (`$VIBETERM_BRIDGE_ADDR` or `$env:VIBETERM_BRIDGE_ADDR`) is set. If unset, ignore this skill.\n\n",
            "## When to Use `vibeterm` vs Built-in Tools\n\n",
            "- **Small read-only lookups in your own repo**: Use your built-in tools or built-in subagents.\n",
            "- **Talking to another VibeTerm window/task** (by sidebar title, `#id`, or repo folder): Always use `vibeterm` below instead of built-in cross-session `send_message`.\n",
            "- **Parallel multi-agent legion (Foreman -> Workers)**: Use `vibeterm spawn` to launch isolated git-worktree child workers across `claude`, `codex`, `agy`, or `grok` with automated `--verify` gates.\n\n",
            "## Peer & Inspection Commands (`vibeterm` is in `$PATH`)\n\n",
            "- `vibeterm whoami [--json]` — Show your own VibeTerm task ID, title, parent ID, and cwd.\n",
            "- `vibeterm list [--json]` — List all tasks (`id`, `name`, `is_self`, `parent_task_id`, `status`, `agent`, `cwd`, `branch`, `verify_status`, `unread_inbox`).\n",
            "- `vibeterm ask \"<target>\" \"<question>\" [--timeout 300] [--json]` — Send prompt to `<target>`, auto-submit, and wait for its clean reply.\n",
            "- `vibeterm send \"<target>\" \"<message>\" [--no-enter] [--json]` — Deliver asynchronously without waiting.\n",
            "- `vibeterm read \"<target>\" [--lines 80] [--raw] [--json]` — Read `<target>`'s latest clean reply (or terminal lines with `--raw`).\n",
            "- `vibeterm diff \"<target>\" [--staged | --base [<ref>]] [--json]` — Inspect `<target>`'s git status and unified diff.\n\n",
            "## Foreman Legion Commands\n\n",
            "- `vibeterm spawn --name \"<title>\" [--prompt \"<spec>\" | --prompt-file \"<file>\"] [--agent claude|codex|agy|grok|shell] [--worktree [<branch>] | --no-worktree] [--base <ref>] [--after <id[,id...]>] [--verify \"<test_cmd>\"] [--max-retries 3] [--json]` — Spawn an isolated child worker (`~/.vibeterm/worktrees/`, copies `.env*`, inherits approval mode; `--after` auto-unblocks on prerequisite completion and cascade-cancels on failure).\n",
            "- `vibeterm watch [--target <t> | --all] [--types <csv>] [--once | --until-idle] [--timeout <secs>] [--json]` — Stream real-time JSONL fleet/task events (`worker_done`, `worker_unblocked`, `verify_failed`, `needs_human`, `worker_dep_failed`, `task_conflict`).\n",
            "- `vibeterm inbox [--all] [--peek] [--json]` — Read structured worker completion, verification failure, or human-approval events.\n",
            "- `vibeterm verify [<target>] --cmd \"<test_cmd>\" [--timeout 300] [--json]` — Run an out-of-band verification command (exit `0` passed, `4` failed).\n",
            "- `vibeterm cleanup [<target> | --done] [--delete-branch] [--force] [--json]` — Close finished child workers and prune external worktrees.\n",
            "- `vibeterm set-status \"<short progress>\" | --clear` — Update your live sidebar status pill.\n",
            "- `vibeterm report \"<summary>\" [--to \"<target>\"]` — Post a structured report to your parent Foreman's (or `<target>`'s) inbox.\n",
            "- `vibeterm help --agent` — Print the complete machine-readable CLI protocol and exit-code table.\n\n",
            "## Coordination Rules\n\n",
            "1. **Fleet shapes (`Slice` | `Arena` | `Interrogate`)**: Partition disjoint files across worktrees (*Slice*), race 2-3 different `--agent` vendors on one hard brief then pick the cleanest base and graft (*Arena*), or spawn a different `--agent` vendor to break a diff where only findings proven by a failing run/repro survive (*Interrogate*).\n",
            "2. **Self-contained specs & autonomous workers**: Workers lack your chat history (`max_depth = 1`, no recursive `spawn`). Include exact files and acceptance bars. Spawned headless workers must **never** block on interactive question tools for reversible choices—decide, avoid scope creep, and report `PASS | ISSUES | BLOCKED` with command evidence via `vibeterm report`.\n",
            "3. **Fast scoped `--verify` on real paths**: Give each worker a fast, targeted, quiet `--verify` command (single crate/file/typecheck with `-q`, seconds not minutes, exercising real user paths) so parallel worktrees do not thrash local CPU/disk; run full-suite builds once after Foreman merge.\n",
            "4. **Guard Foreman context & no ping-pong**: `vibeterm ask` captures the target's normal reply automatically (never tell `<target>` to call `vibeterm` back). Prefer `--json` on `list`/`inbox`/`diff`/`verify`, never paste raw worker logs into main context, and close via `inbox --json` -> `diff` -> merge & final verify -> `cleanup --done`.\n",
            "5. **Human safety gates**: Exit code `3` or inbox `needs_human` means a task hit a permission prompt (`waiting_input`) or loop limit—ask the user to check it in VibeTerm.\n",
        ),
        ver = ver
    )
}

/// 根据 `enabled`(`config.toml` `agent_bridge`)在后台同步或卸载全局 `vibeterm` Skill。
/// 若处于隔离测试环境(`VIBETERM_CONFIG_DIR` 已覆盖且未显式指定 `VIBETERM_SKILL_HOME`),自动跳过真实 `$HOME`。
pub(crate) fn sync_global_skills(enabled: bool) {
    #[cfg(any(test, debug_assertions))]
    let test_home_override = std::env::var_os("VIBETERM_SKILL_HOME")
        .filter(|raw| !raw.is_empty())
        .map(PathBuf::from);
    #[cfg(not(any(test, debug_assertions)))]
    let test_home_override: Option<PathBuf> = None;

    let home = match test_home_override {
        Some(h) => h,
        None => {
            if std::env::var_os("VIBETERM_CONFIG_DIR").is_some() {
                return;
            }
            match dirs::home_dir() {
                Some(h) => h,
                None => return,
            }
        }
    };
    let grok_override = validated_abs_env_path("GROK_HOME");
    sync_global_skills_in(&home, grok_override.as_deref(), enabled);
}

fn validated_abs_env_path(var: &str) -> Option<PathBuf> {
    std::env::var(var)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && !vibeterm_config::is_unc_or_device_path(s))
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false)
}

pub(crate) fn has_symlink_component_between(base: &Path, target: &Path) -> bool {
    let Ok(rel) = target.strip_prefix(base) else {
        return true;
    };
    let mut cur = base.to_path_buf();
    for comp in rel.components() {
        cur.push(comp);
        if let Ok(meta) = std::fs::symlink_metadata(&cur) {
            if meta.file_type().is_symlink() {
                return true;
            }
        }
    }
    false
}

/// 收集 `(可选前置厂商根目录, 目标 skills 父目录)` 列表:
///   - `~/.agents/skills`: 跨厂商通用 Agent Skills 标准目录(Codex / Grok / OpenCode / Gemini CLI), 始终作为主挂载点;
///   - `~/.claude/skills`、`~/.codex/skills`、`~/.gemini/config/skills`、`~/.grok/skills`(或 `$GROK_HOME/skills`):
///     仅当对应厂商根目录真实存在时才写入, 避免在未安装某 CLI 的机器主目录下生成多余空目录。
fn candidate_skills_roots(
    home: &Path,
    grok_home_override: Option<&Path>,
) -> Vec<(Option<PathBuf>, PathBuf)> {
    let claude_root = validated_abs_env_path("CLAUDE_CONFIG_DIR")
        .filter(|_| std::env::var_os("VIBETERM_SKILL_HOME").is_none())
        .unwrap_or_else(|| home.join(".claude"));
    let codex_root = validated_abs_env_path("CODEX_HOME")
        .filter(|_| std::env::var_os("VIBETERM_SKILL_HOME").is_none())
        .unwrap_or_else(|| home.join(".codex"));
    let grok_root = grok_home_override
        .map(Path::to_path_buf)
        .unwrap_or_else(|| home.join(".grok"));
    vec![
        (None, home.join(".agents").join("skills")),
        (Some(claude_root.clone()), claude_root.join("skills")),
        (Some(codex_root.clone()), codex_root.join("skills")),
        (
            Some(home.join(".gemini")),
            home.join(".gemini").join("config").join("skills"),
        ),
        (Some(grok_root.clone()), grok_root.join("skills")),
    ]
}

pub(crate) fn sync_global_skills_in(home: &Path, grok_home_override: Option<&Path>, enabled: bool) {
    if !is_real_dir(home) {
        return;
    }
    let content = if enabled {
        Some(rendered_skill_md())
    } else {
        None
    };

    for (vendor_gate, skills_root) in candidate_skills_roots(home, grok_home_override) {
        let anchor = vendor_gate.as_deref().unwrap_or(home);
        if let Some(ref content_str) = content {
            if let Some(ref gate) = vendor_gate {
                if !is_real_dir(gate) {
                    continue;
                }
            }
            install_one(anchor, &skills_root, content_str);
        } else {
            uninstall_one(anchor, &skills_root);
        }
    }
}

fn install_one(anchor: &Path, skills_root: &Path, content: &str) {
    let skill_dir = skills_root.join(SKILL_DIR_NAME);
    let skill_file = skill_dir.join(SKILL_FILE_NAME);

    if has_symlink_component_between(anchor, &skill_file) {
        tracing::warn!(
            path = %skill_file.display(),
            "skipping global vibeterm skill sync due to symlink component"
        );
        return;
    }

    if let Ok(meta) = std::fs::symlink_metadata(&skill_file) {
        if !meta.file_type().is_file() || meta.len() > MAX_EXISTING_SKILL_BYTES {
            return;
        }
        if let Ok(existing) = std::fs::read_to_string(&skill_file) {
            if existing == content {
                return;
            }
            if !existing.contains(MANAGED_MARKER) {
                tracing::info!(
                    path = %skill_file.display(),
                    "preserving user-authored vibeterm SKILL.md without managed-by marker"
                );
                return;
            }
        } else {
            return;
        }
    }

    if let Err(e) = std::fs::create_dir_all(&skill_dir) {
        tracing::debug!(err = %e, path = %skill_dir.display(), "create skill dir failed");
        return;
    }
    if has_symlink_component_between(anchor, &skill_dir) {
        return;
    }
    if let Err(e) = vibeterm_config::atomic_write(&skill_file, content.as_bytes()) {
        tracing::warn!(err = %e, path = %skill_file.display(), "write global vibeterm SKILL.md failed");
    }
}

fn uninstall_one(anchor: &Path, skills_root: &Path) {
    let skill_dir = skills_root.join(SKILL_DIR_NAME);
    let skill_file = skill_dir.join(SKILL_FILE_NAME);

    if has_symlink_component_between(anchor, &skill_file) {
        return;
    }
    let Ok(meta) = std::fs::symlink_metadata(&skill_file) else {
        return;
    };
    if !meta.file_type().is_file() || meta.len() > MAX_EXISTING_SKILL_BYTES {
        return;
    }
    let Ok(existing) = std::fs::read_to_string(&skill_file) else {
        return;
    };
    if !existing.contains(MANAGED_MARKER) {
        return;
    }
    if std::fs::remove_file(&skill_file).is_ok() {
        // 非递归删除:仅当 vibeterm/ 目录内没有用户额外放置的其他文件时才顺带移除空目录
        let _ = std::fs::remove_dir(&skill_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rendered_skill_conforms_to_strict_cross_cli_frontmatter_rules() {
        let md = rendered_skill_md();
        assert!(
            !md.contains('\r'),
            "SKILL.md must strictly use LF (\\n) even on Windows"
        );
        assert!(md.starts_with("---\n"), "must start with YAML frontmatter");
        let rest = &md[4..];
        let end = rest
            .find("\n---\n")
            .expect("must close YAML frontmatter with \\n---\\n");
        let fm = &rest[..end];

        // 仅允许 name / description / metadata 顶层键(对齐 codex-cli 0.180+ 白名单)
        for line in fm.lines() {
            if !line.starts_with(' ') && !line.trim().is_empty() {
                let key = line.split(':').next().unwrap().trim();
                assert!(
                    matches!(key, "name" | "description" | "metadata"),
                    "unexpected frontmatter top-level key: {key}"
                );
            }
        }
        assert!(fm.contains("name: vibeterm\n"));
        assert!(fm.contains(MANAGED_MARKER));

        // 提取 description 折叠文本, 确认无 `<` 或 `>` 且长度 <= 1024
        let desc_start = fm.find("description:").unwrap();
        let meta_start = fm.find("metadata:").unwrap();
        let desc_block = &fm[desc_start..meta_start];
        let desc_body = desc_block
            .strip_prefix("description: >-\n")
            .expect("expected folded description header");
        assert!(
            !desc_body.contains('<') && !desc_body.contains('>'),
            "description body must not contain angle brackets (< or >): {desc_body}"
        );
        assert!(
            desc_body.len() <= 1024,
            "description too long: {}",
            desc_body.len()
        );

        // 正文控制在精炼 ~45 行以内且具备非 VibeTerm 环境静默守门
        let body = &rest[end + 5..];
        assert!(body.contains("VIBETERM_BRIDGE_ADDR"));
        assert!(
            body.lines().count() <= 45,
            "SKILL.md body should stay concise (<=45 lines), got {}",
            body.lines().count()
        );
    }

    #[test]
    fn sync_installs_updates_preserves_custom_and_cleanly_uninstalls() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();

        // 模拟本机已安装 claude / codex / agy, 未安装 grok
        for d in [".claude", ".codex", ".gemini"] {
            std::fs::create_dir_all(home.join(d)).unwrap();
        }

        // 在 .codex 中预置一份用户手写的非托管 SKILL.md -> 必须被完整保留、不得覆盖或卸载
        let custom_dir = home.join(".codex").join("skills").join("vibeterm");
        std::fs::create_dir_all(&custom_dir).unwrap();
        let custom_file = custom_dir.join("SKILL.md");
        std::fs::write(
            &custom_file,
            "---\nname: vibeterm\ndescription: custom\n---\nuser custom\n",
        )
        .unwrap();

        sync_global_skills_in(home, None, true);

        let agents_md = home.join(".agents/skills/vibeterm/SKILL.md");
        let claude_md = home.join(".claude/skills/vibeterm/SKILL.md");
        let agy_md = home.join(".gemini/config/skills/vibeterm/SKILL.md");
        let grok_md = home.join(".grok/skills/vibeterm/SKILL.md");

        assert!(agents_md.is_file(), ".agents/skills must always be synced");
        assert!(claude_md.is_file(), ".claude/skills must be synced");
        assert!(agy_md.is_file(), ".gemini/config/skills must be synced");
        assert!(
            !grok_md.exists() && !home.join(".grok").exists(),
            "missing vendor root (.grok) must not be created"
        );
        assert!(
            std::fs::read_to_string(&custom_file)
                .unwrap()
                .contains("user custom"),
            "user-authored SKILL.md without managed marker must not be overwritten"
        );

        // 关闭开关 -> 仅移除托管文件与空目录, 用户手写文件保持完好
        sync_global_skills_in(home, None, false);
        assert!(!agents_md.exists());
        assert!(!home.join(".agents/skills/vibeterm").exists());
        assert!(!claude_md.exists());
        assert!(!agy_md.exists());
        assert!(
            custom_file.is_file(),
            "user-authored SKILL.md must survive uninstall"
        );
    }

    #[cfg(unix)]
    #[test]
    fn sync_refuses_to_follow_symlinks() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path();
        let outside = tempfile::tempdir().unwrap();
        let victim = outside.path().join("SKILL.md");
        std::fs::write(&victim, "managed-by: vibeterm\ndo not touch").unwrap();

        std::fs::create_dir_all(home.join(".claude/skills")).unwrap();
        std::os::unix::fs::symlink(outside.path(), home.join(".claude/skills/vibeterm")).unwrap();

        sync_global_skills_in(home, None, true);
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "managed-by: vibeterm\ndo not touch"
        );
        sync_global_skills_in(home, None, false);
        assert!(victim.is_file(), "symlink target must never be unlinked");
    }
}
