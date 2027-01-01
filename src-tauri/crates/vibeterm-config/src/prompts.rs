//! prompts.toml — 用户的 prompt 模板
//!
//! 结构:
//!   prompts = [
//!     { id = "review", name = "Code review", content = "Review this code:\n{{cursor}}\n" },
//!     ...
//!   ]
//!
//! 模板变量:`{{cursor}}` 标记光标停留位置(Web 端插入后定位光标)

use serde::{Deserialize, Serialize};

/// 区分两类 prompt
///   - Agent: 给 LLM agent (claude / codex / aider 等) 的提问片段, 自然语言
///   - Terminal: 给 shell (zsh / bash) 的命令片段, 通常含 cursor 占位让用户调参
///
/// Picker 根据当前 task 的 agent_kind 自动过滤显示哪一类.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default, specta::Type)]
#[serde(rename_all = "lowercase")]
pub enum PromptKind {
    #[default]
    Agent,
    Terminal,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct PromptEntry {
    pub id: String,
    /// 显示名. 内置预设的 i18n key 是 `prompts.preset.<id>.name`, 前端先查 i18n,
    /// 找不到再 fallback 到此 name. 用户自定义的 prompt 不会撞 i18n key, 直接用 name.
    pub name: String,
    pub content: String,
    /// 旧 prompts.toml 没此字段时按 "agent" 处理 (历史 prompt 都是给 agent 的).
    #[serde(default)]
    pub kind: PromptKind,
    #[serde(default)]
    pub shortcut: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, specta::Type)]
pub struct PromptsFile {
    #[serde(default = "default_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub prompts: Vec<PromptEntry>,
}

impl Default for PromptsFile {
    /// 首次启动时默认装两类示例 prompt — 来自真实高频证据 (调研报告基于
    /// awesome-claude-code 36.8k★ / Copilot Chat docs / Aider docs / oh-my-zsh /
    /// JetBrains DevEcosystem 2025 等 40+ 源).
    ///
    /// 用户改 prompts.toml 后这个 default 不再生效 (用户的文件完全替换).
    ///
    /// Agent: 内容英文 (LLM 兼容性最好), name 三语 " · " 分隔 (中/英/日 一行显示).
    /// Terminal: AI CLI 一键启动 + git 高频 + 端口/进程 + 搜索 + tail.
    fn default() -> Self {
        // 内置预设 — name 字段填 id (i18n fallback);前端按 lang 查 i18n key
        // `prompts.preset.<id>.name`, 找不到就显示 id. content 是给 LLM / shell
        // 的实际文本, 不走 i18n.
        let p = |id: &str, content: &str, kind: PromptKind| PromptEntry {
            id: id.into(),
            name: id.into(),
            content: content.into(),
            kind,
            shortcut: None,
        };
        let agent = |id, content| p(id, content, PromptKind::Agent);
        let term = |id, content| p(id, content, PromptKind::Terminal);
        let mut prompts = vec![
            // ===== Agent (前端按 lang 翻译 id → 显示名) =====
            agent("explain", "Explain this code, focusing on the non-obvious parts:\n{{cursor}}"),
            agent("fix-error", "This throws an error. Diagnose root cause and fix.\n\nERROR:\n{{cursor}}\n\nCODE:\n"),
            agent("tests", "Write focused unit tests covering edge cases. Use the project's existing framework:\n{{cursor}}"),
            agent("review", "Review this code for bugs, performance issues, and idiom violations. Be specific:\n{{cursor}}"),
            agent("refactor", "Refactor for clarity and maintainability. Keep behavior identical, no scope creep:\n{{cursor}}"),
            agent("commit-msg", "Write a concise conventional-commits message for the staged diff. Format: <type>: <subject> with optional body. Type one of feat/fix/refactor/docs/test/chore/perf/ci. Diff:\n{{cursor}}"),
            agent("create-pr", "Draft a pull request title (under 70 chars) and a body with ## Summary (3 bullets) and ## Test plan (checklist). Context:\n{{cursor}}"),
            agent("plan", "Plan the implementation step by step BEFORE coding. List: files to touch, risks, validation strategy. Don't write code yet.\n{{cursor}}"),
            agent("security", "Review for security issues: injection, secrets, unsafe input handling, auth/authz, OWASP Top 10. Be specific about each finding.\n{{cursor}}"),
            agent("docs", "Add concise doc comments explaining the WHY (not the WHAT). Skip obvious lines:\n{{cursor}}"),
        ];
        prompts.extend(fleet_agent_presets());
        prompts.extend([
            // ===== Terminal: AI CLI 一键 =====
            term(
                "claude-yolo",
                "claude --dangerously-skip-permissions{{cursor}}",
            ),
            term(
                "codex-auto",
                "codex --sandbox workspace-write --ask-for-approval never{{cursor}}",
            ),
            term(
                "codex-yolo",
                "codex --dangerously-bypass-approvals-and-sandbox{{cursor}}",
            ),
            term("aider-arch", "aider --architect{{cursor}}"),
            term("gemini", "gemini{{cursor}}"),
            // ===== Terminal: git =====
            term("git-status", "git status -sb{{cursor}}"),
            term("git-diff", "git diff{{cursor}}"),
            term("git-log", "git log --oneline -20{{cursor}}"),
        ]);
        #[cfg(target_os = "windows")]
        prompts.extend(default_windows_terminal_presets());
        #[cfg(not(target_os = "windows"))]
        prompts.extend(default_unix_terminal_presets());
        Self {
            schema_version: CURRENT_PROMPTS_SCHEMA_VERSION,
            prompts,
        }
    }
}

const CURRENT_PROMPTS_SCHEMA_VERSION: u32 = 2;

fn agent_preset(id: &str, content: &str) -> PromptEntry {
    PromptEntry {
        id: id.into(),
        name: id.into(),
        content: content.into(),
        kind: PromptKind::Agent,
        shortcut: None,
    }
}

/// v1.2.6 新增的三条多 Agent 军团编排内置预设(单段无内嵌换行,防止写入 TUI 输入框时误触发自动回车提交)。
fn fleet_agent_presets() -> Vec<PromptEntry> {
    vec![
        agent_preset(
            "fleet-slice",
            "Use vibeterm fleet (Swarm Slice): decompose this goal into non-overlapping file slices, spawn parallel isolated worktree workers with fast scoped quiet --verify gates (workers decide reversible details autonomously without interactive questions and report PASS/ISSUES/BLOCKED with evidence), then review diffs, merge, run full verification once, and cleanup --done. Goal: {{cursor}}",
        ),
        agent_preset(
            "fleet-arena",
            "Use vibeterm fleet (Multi-Model Arena): spawn 2-3 isolated worktree workers across different installed --agent vendors on this exact same brief with a fast --verify gate. Score each candidate's diff and verification result against concrete engineering criteria, pick the cleanest base, graft any superior edge-case handling from the others, run final verification, and cleanup. Brief: {{cursor}}",
        ),
        agent_preset(
            "fleet-interrogate",
            "Use vibeterm fleet (Adversarial Interrogate): spawn 1-2 isolated worktree reviewers using a different --agent vendor from yourself to try breaking the current changes. Only keep findings proven by a real failing test, repro command, or concrete error output (drop hypothetical or style nits), verify survivors yourself, report the proven defects, and cleanup. Target scope: {{cursor}}",
        ),
    ]
}

fn term_preset(id: &str, content: &str) -> PromptEntry {
    PromptEntry {
        id: id.into(),
        name: id.into(),
        content: content.into(),
        kind: PromptKind::Terminal,
        shortcut: None,
    }
}

#[cfg(any(not(target_os = "windows"), test))]
fn default_unix_terminal_presets() -> Vec<PromptEntry> {
    vec![
        term_preset(
            "git-commit-all",
            "git add -A && git commit -m \"{{cursor}}\"",
        ),
        term_preset(
            "git-worktree",
            "git worktree add ../{{cursor}} -b {{cursor}}",
        ),
        // ===== Terminal: 进程 / 端口 =====
        term_preset("port-find", "lsof -i :{{cursor}}"),
        term_preset("port-kill", "kill -9 $(lsof -ti:{{cursor}})"),
        term_preset("ps-grep", "ps aux | grep {{cursor}}"),
        // ===== Terminal: 日志 / 搜索 =====
        term_preset("tail-log", "tail -f {{cursor}}"),
        term_preset("grep-rn", "grep -rn \"{{cursor}}\" ."),
        term_preset("find-name", "find . -name \"*{{cursor}}*\""),
    ]
}

/// Windows 终端预设(同时兼容 Windows PowerShell 5.1 与 PowerShell 7 `pwsh`)。
#[cfg(any(target_os = "windows", test))]
fn default_windows_terminal_presets() -> Vec<PromptEntry> {
    vec![
        term_preset(
            "git-commit-all",
            "git add -A; if ($?) { git commit -m \"{{cursor}}\" }",
        ),
        term_preset("git-worktree", "git worktree add ../{{cursor}} -b {{cursor}}"),
        // ===== Terminal: 进程 / 端口 =====
        term_preset("port-find", "Get-NetTCPConnection -LocalPort {{cursor}}"),
        term_preset(
            "port-kill",
            "Get-NetTCPConnection -LocalPort {{cursor}} | ForEach-Object { Stop-Process -Id $_.OwningProcess -Force }",
        ),
        term_preset(
            "ps-grep",
            "Get-Process | Where-Object Name -like \"*{{cursor}}*\"",
        ),
        // ===== Terminal: 日志 / 搜索 =====
        term_preset("tail-log", "Get-Content -Wait {{cursor}}"),
        term_preset(
            "grep-rn",
            "Select-String -Path * -Pattern \"{{cursor}}\" -Recurse",
        ),
        term_preset(
            "find-name",
            "Get-ChildItem -Recurse -Filter \"*{{cursor}}*\"",
        ),
    ]
}

fn default_version() -> u32 {
    1
}

impl PromptsFile {
    /// 将旧版 `schema_version < 2` 的用户 `prompts.toml` 无损升级到 v2:
    /// 完整保留用户已有修改与自定义项,仅补齐缺失的三条 `fleet-*` 军团模板(插在最后一个 Agent 模板之后),
    /// 并将 `schema_version` 升至 2(若用户此后主动删除某条 `fleet-*` 并保存,因已是 v2 不会再次强塞)。
    fn migrate_in_place(&mut self) -> bool {
        if self.schema_version >= CURRENT_PROMPTS_SCHEMA_VERSION {
            return false;
        }
        let missing: Vec<PromptEntry> = fleet_agent_presets()
            .into_iter()
            .filter(|preset| !self.prompts.iter().any(|p| p.id == preset.id))
            .collect();
        if !missing.is_empty() {
            let insert_at = self
                .prompts
                .iter()
                .rposition(|p| p.kind == PromptKind::Agent)
                .map(|idx| idx + 1)
                .unwrap_or(0);
            self.prompts.splice(insert_at..insert_at, missing);
        }
        self.schema_version = CURRENT_PROMPTS_SCHEMA_VERSION;
        true
    }

    pub fn load() -> Self {
        let p = match super::prompts_toml_path() {
            Ok(p) => p,
            Err(_) => return Self::default(),
        };
        if !p.exists() {
            return Self::default();
        }
        match std::fs::read_to_string(&p) {
            Ok(s) => match toml::from_str::<Self>(&s) {
                Ok(mut parsed) => {
                    if parsed.migrate_in_place() {
                        let _ = parsed.save();
                    }
                    parsed
                }
                Err(e) => {
                    tracing::warn!(err = %e, "prompts parse failed, fallback default");
                    Self::default()
                }
            },
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) -> Result<(), super::ConfigError> {
        let p = super::prompts_toml_path()?;
        let s = toml::to_string_pretty(self)?;
        super::atomic_write(&p, s.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_and_unix_terminal_presets_match_ids_and_are_pwsh51_safe() {
        let unix_ids: Vec<_> = default_unix_terminal_presets()
            .into_iter()
            .map(|p| p.id)
            .collect();
        let win = default_windows_terminal_presets();
        let win_ids: Vec<_> = win.iter().map(|p| p.id.clone()).collect();
        assert_eq!(unix_ids, win_ids);
        for entry in &win {
            assert!(
                !entry.content.contains("&&"),
                "PS 5.1 does not support &&: {}",
                entry.id
            );
            assert!(
                !entry.content.contains("lsof"),
                "Windows preset must not use lsof: {}",
                entry.id
            );
        }
    }

    #[test]
    fn v1_prompts_migrate_to_v2_once_and_fleet_presets_have_no_newlines() {
        for preset in fleet_agent_presets() {
            assert!(
                !preset.content.contains('\n') && !preset.content.contains('\r'),
                "fleet preset {} must stay single-paragraph to avoid premature TUI submit",
                preset.id
            );
            assert!(preset.content.ends_with("{{cursor}}"));
        }

        let mut v1 = PromptsFile {
            schema_version: 1,
            prompts: vec![
                PromptEntry {
                    id: "my-custom".into(),
                    name: "My Custom".into(),
                    content: "Custom prompt".into(),
                    kind: PromptKind::Agent,
                    shortcut: None,
                },
                term_preset("git-status", "git status -sb"),
            ],
        };
        assert!(v1.migrate_in_place());
        assert_eq!(v1.schema_version, CURRENT_PROMPTS_SCHEMA_VERSION);
        assert_eq!(v1.prompts[0].id, "my-custom");
        assert!(v1.prompts.iter().any(|p| p.id == "fleet-slice"));
        assert!(v1.prompts.iter().any(|p| p.id == "fleet-arena"));
        assert!(v1.prompts.iter().any(|p| p.id == "fleet-interrogate"));
        assert_eq!(v1.prompts.last().unwrap().id, "git-status");

        // 用户在 v2 下主动删掉 fleet-arena 后再次加载迁移,不得重新塞回
        v1.prompts.retain(|p| p.id != "fleet-arena");
        assert!(!v1.migrate_in_place());
        assert!(!v1.prompts.iter().any(|p| p.id == "fleet-arena"));
    }
}
