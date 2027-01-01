//! prompts.toml — 用户的 prompt 模板与终端命令预设库
//!
//! 结构:
//!   schema_version = 3
//!   prompts = [
//!     { id = "grill-align", name = "grill-align", content = "...", kind = "agent" },
//!     ...
//!   ]
//!
//! 模板变量:`{{cursor}}` 标记光标停留位置(Web 端以 Bracketed Paste 安全注入后按字素步数回退定位光标)。

use serde::{Deserialize, Serialize};

/// 区分两类 prompt:
///   - Agent: 给 AI coding agent (claude / codex / agy / grok 等) 的结构化工程指令
///   - Terminal: 给 shell (zsh / bash / PowerShell 等) 的高频命令预设
///
/// Picker 根据当前焦点终端的实时嗅探结果自动过滤显示对应类别。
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
    /// 显示名. 内置预设默认填 id;前端当 `name == id` 时查 i18n `prompts.preset.<id>.name`,
    /// 若用户自定义改名(`name != id`)或自建条目,直接优先显示用户名称。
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

const CURRENT_PROMPTS_SCHEMA_VERSION: u32 = 3;

fn agent_preset(id: &str, content: &str) -> PromptEntry {
    PromptEntry {
        id: id.into(),
        name: id.into(),
        content: content.into(),
        kind: PromptKind::Agent,
        shortcut: None,
    }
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

/// v3 内置 SOTA Agent 工程模板(提炼自 2026–2027 广泛认可的一线开源 Agent Skill 体系:
/// poteto / Cursor pstack 与三大元技能、Matt Pocock grill-me & vertical-slice TDD、
/// Garry Tan gstack plan-eng-review & review、obra/superpowers 排障与验证铁律、
/// Addy Osmani doubt-driven & spec-driven、Boris Cherny 闭环验证原则、unslop-dashboard 五层洗练)。
///
/// 注意:各条目的英文默认 `content` 必须与 `en.json` 中 `prompts.preset.<id>.content` 完全一致,
/// 前端据此判断用户是否手工改写过内置正文。
pub fn default_agent_presets() -> Vec<PromptEntry> {
    vec![
        // ===== 1. 对齐与立项 (Align & Spec) =====
        agent_preset(
            "grill-align",
            "Before writing any code, align with me so zero hidden assumptions remain:\n1. Restate my core goal, the underlying problem, and the smallest change that solves it in plain words.\n2. Map open decisions as a design tree. Look up codebase facts yourself instead of asking me what the repo can tell you.\n3. Ask only the current frontier of unresolved decisions in one concise numbered round, giving your recommended option and its trade-off for each (so \"yes\" accepts your recommendation). Wait for my reply before touching code.\n\nGoal / Idea:\n{{cursor}}",
        ),
        agent_preset(
            "eng-arch-plan",
            "Do not write production code yet. Review this against the actual codebase and produce a build-ready engineering plan:\n1. Data shapes, state ownership, and exact interface/module boundaries.\n2. What plans usually forget: concurrent/re-entrant runs, partial-failure recovery, backward compatibility, and cross-platform edge cases.\n3. Ordered file-by-file change list plus a concrete verification matrix covering both happy paths and failure branches.\nDecide reversible engineering details yourself; ask only user-visible trade-offs with a clear recommendation.\n\nFeature / Scope:\n{{cursor}}",
        ),
        agent_preset(
            "empirical-research",
            "Investigate this idea empirically instead of guessing or summarizing surface docs:\n1. Isolate the 1-2 load-bearing assumptions this idea stands or falls on.\n2. Run the cheapest falsification test first (minimal throwaway prototype, real measurement, or primary source/code verification).\n3. Conclude with a crisp verdict — Adopt | Adapt | Reject | Ask — backed by concrete evidence, measured trade-offs, and project fit.\n\nHypothesis / Proposal:\n{{cursor}}",
        ),
        agent_preset(
            "design-principles",
            "Audit this repository's architecture, trade-off history, and constraints to distill durable decision principles (`P1..Pn`):\n- Ban generic platitudes (\"write clean, fast, maintainable code\").\n- Phrase every principle as a real conflict tie-breaker: \"When X conflicts with Y, choose X, because Z.\"\n- Ground each principle with concrete positive/negative examples from this codebase and how an agent can verify compliance autonomously.\n\nTarget scope / Context:\n{{cursor}}",
        ),
        agent_preset(
            "project-goals",
            "Define measurable success goals and anti-gaming guardrails (`G1..Gn`) for this project or subsystem:\n1. Current baseline and a script-verifiable target metric for each goal.\n2. Anti-Goodhart guardrail: invariants, UX quality, or reliability bounds that must never be sacrificed to move the metric.\n3. Explicit non-goals and the exact verification commands that prove progress.\n\nProject / Subsystem:\n{{cursor}}",
        ),
        // ===== 2. 深潜与实现 (Debug & Build) =====
        agent_preset(
            "repro-root-cause",
            "Follow the Systematic Debugging Iron Law — no speculative fixes before root-cause proof:\n1. Read the full error/trace and recent changes, then reproduce consistently with a failing test or minimal command (instrument component boundaries if multi-layered).\n2. Trace actual dataflow to the root cause rather than masking symptoms; if 2 fix attempts fail, stop patching and question the architectural premise.\n3. Apply the smallest root-cause fix and prove the repro turns red -> green with zero regressions.\n\nBug / Symptom:\n{{cursor}}",
        ),
        agent_preset(
            "tdd-vertical",
            "Implement via vertical-slice TDD at public seams — no production code before a watched failing test:\n1. Confirm the public interface seams to test real behavior (avoid mocking internal collaborators or tautological assertions).\n2. Work one minimal behavior slice at a time: write the test and watch it fail for the expected reason (RED) -> write minimal code to pass (GREEN) -> refactor cleanly while staying green (REFACTOR).\n\nCapability to build:\n{{cursor}}",
        ),
        agent_preset(
            "subtract-refactor",
            "Refactor by subtracting before adding — zero behavior drift, zero scope creep:\n1. Apply the deletion test first: remove dead code, pass-through shallow wrappers, duplicated state, and obsolete branches.\n2. Consolidate scattered callers into deep modules with simple public interfaces and a single source of truth per state.\n3. Keep external behavior 100% identical and verify after each step with existing tests and static checks.\n\nTarget module / Area:\n{{cursor}}",
        ),
        agent_preset(
            "unslop-ui",
            "Refine this UI through the 5-layer Unslop workflow while preserving 100% of existing bindings, shortcuts, and test selectors:\n1. Rhythm & Space: unify spacing tokens and give dense controls clean breathing room.\n2. De-boxing & Color Budget: replace nested borders, heavy cards, and AI-slop gradients with subtle surface elevation; reserve accent color strictly for active focus and semantic state.\n3. Unified Icons: use one consistent stroke icon family and optical size; remove decorative emojis.\n4. Typography: sharpen hierarchy and enforce `tabular-nums` on all live counters/metrics.\n5. States & Contrast: complete hover, focus-visible, empty, and truncation states meeting WCAG AA contrast.\n\nTarget view / Component:\n{{cursor}}",
        ),
        // ===== 3. 审计与巡航 (Audit & Loop) =====
        agent_preset(
            "redline-audit",
            "Run an adversarial pre-release audit on the target code/diff (report findings first; do not edit files until confirmed):\n1. Hunt for high-blast-radius and irreversible defects: security/injection/secret leaks, concurrency races/deadlocks/resource leaks, half-failed dirty state, macOS + Windows compatibility traps, edge crashes, and false-positive tests.\n2. Report only concrete defects graded `P0 / P1 / P2` with exact `file:line`, trigger condition, and failure consequence (drop style nits and unverified guesses).\n3. Provide the minimal root-cause fix strategy and verification check for each finding.\n\nAudit scope:\n{{cursor}}",
        ),
        agent_preset(
            "overnight-loop",
            "Run an autonomous closed-loop execution cycle until every objective verification gate passes:\n1. Decide reversible engineering details autonomously using repo conventions (pause only for irreversible blast radius or core product ambiguity).\n2. Loop strictly: make one focused change -> run fresh build, lint, and real-path tests -> keep if verified green, revert immediately if regressed.\n3. Maintain a concise decision log (change, rationale, measured output) and never claim completion without fresh passing command output.\n\nMission & Acceptance Gate:\n{{cursor}}",
        ),
        agent_preset(
            "encode-lesson",
            "Prevent this class of mistake from ever recurring by encoding the fix at the highest viable structural level (do not just apologize or add prose):\n1. Architecture: establish a single owner/source of truth, hide footgun internals, and delete bad copy-target patterns.\n2. Types & Static Checks: make the invalid state unrepresentable at compile time, or add a lint/CI check whose error message names the exact fix.\n3. Behavior Regression Test: add a test that fails without the fix and passes with it.\n4. Terse Agent Rule last (only for judgment calls mechanics cannot enforce), and prove the new guard catches the real mistake.\n\nMistake / Correction to encode:\n{{cursor}}",
        ),
        // ===== 4. 多 Agent 军团编排 (Multi-Agent Fleet) =====
        agent_preset(
            "fleet-slice",
            "Orchestrate a `vibeterm` Swarm Slice parallel build:\n1. Decompose the goal into non-overlapping file/module slices so workers never collide.\n2. Spawn isolated worktree workers (`vibeterm spawn`) with fast, scoped, quiet `--verify` gates; instruct workers to decide reversible details autonomously without interactive prompts and report `PASS / ISSUES / BLOCKED` with proof.\n3. Collect `vibeterm inbox --json`, review every diff, merge cleanly, run the full verification suite once, and `vibeterm cleanup --done`.\n\nGoal:\n{{cursor}}",
        ),
        agent_preset(
            "fleet-arena",
            "Orchestrate a `vibeterm` Multi-Model Arena bakeoff:\n1. Spawn 2-3 isolated worktree workers (`vibeterm spawn`) across different installed `--agent` vendors on this exact same brief with a fast `--verify` gate.\n2. Compare each candidate's diff and verification evidence against explicit engineering criteria (simplicity, boundary cleanliness, edge-case coverage).\n3. Select the cleanest implementation as base, manually graft any superior edge-case handling from runners-up, run final verification, and cleanup arena branches.\n\nBrief:\n{{cursor}}",
        ),
        agent_preset(
            "fleet-interrogate",
            "Orchestrate a `vibeterm` Cross-Model Adversarial Interrogate review:\n1. Spawn 1-2 isolated worktree reviewers (`vibeterm spawn`) using a different `--agent` vendor from yourself tasked purely with breaking the current changes.\n2. Keep only defects proven by a real failing test, repro command, or concrete error output (discard hypothetical risks and style nits).\n3. Reproduce and verify surviving findings yourself, deliver the proven defect report, and cleanup review worktrees.\n\nTarget scope:\n{{cursor}}",
        ),
    ]
}

/// 跨平台通用的终端预设(四大 AI CLI 启动/续接 + Git 基础命令)。
fn default_common_terminal_presets() -> Vec<PromptEntry> {
    vec![
        // ===== 四大 AI CLI 一键启动与续接 =====
        term_preset(
            "claude-auto",
            "claude --dangerously-skip-permissions{{cursor}}",
        ),
        term_preset("claude-resume", "claude -c{{cursor}}"),
        term_preset(
            "codex-auto",
            "codex --sandbox workspace-write --ask-for-approval never{{cursor}}",
        ),
        term_preset(
            "codex-yolo",
            "codex --dangerously-bypass-approvals-and-sandbox{{cursor}}",
        ),
        term_preset("codex-resume", "codex resume --last{{cursor}}"),
        term_preset("agy-auto", "agy --mode auto{{cursor}}"),
        term_preset("agy-resume", "agy -c{{cursor}}"),
        term_preset("grok-auto", "grok --always-approve{{cursor}}"),
        term_preset("grok-resume", "grok -c{{cursor}}"),
        // ===== Git 跨平台高频 =====
        term_preset("git-status", "git status -sb{{cursor}}"),
        term_preset("git-diff", "git diff{{cursor}}"),
        term_preset(
            "git-log",
            "git log --oneline --graph --decorate -20{{cursor}}",
        ),
    ]
}

#[cfg(any(not(target_os = "windows"), test))]
fn default_unix_terminal_presets() -> Vec<PromptEntry> {
    vec![
        term_preset(
            "git-commit-all",
            "git add -A && git commit -m \"{{cursor}}\"",
        ),
        term_preset("git-worktree", "git worktree add ../{{cursor}}"),
        // ===== 进程 / 端口 =====
        term_preset("port-find", "lsof -nP -i :{{cursor}}"),
        term_preset("port-kill", "kill -9 $(lsof -ti :{{cursor}})"),
        term_preset("ps-grep", "ps aux | grep -i \"{{cursor}}\""),
        // ===== 日志 / 搜索 =====
        term_preset("tail-log", "tail -n 100 -f {{cursor}}"),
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
        term_preset("git-worktree", "git worktree add ../{{cursor}}"),
        // ===== 进程 / 端口 =====
        term_preset("port-find", "Get-NetTCPConnection -LocalPort {{cursor}}"),
        term_preset(
            "port-kill",
            "Get-NetTCPConnection -LocalPort {{cursor}} | ForEach-Object { Stop-Process -Id $_.OwningProcess -Force }",
        ),
        term_preset(
            "ps-grep",
            "Get-Process | Where-Object Name -like \"*{{cursor}}*\"",
        ),
        // ===== 日志 / 搜索 =====
        term_preset("tail-log", "Get-Content -Tail 100 -Wait {{cursor}}"),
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

fn default_terminal_presets() -> Vec<PromptEntry> {
    let mut out = default_common_terminal_presets();
    #[cfg(target_os = "windows")]
    out.extend(default_windows_terminal_presets());
    #[cfg(not(target_os = "windows"))]
    out.extend(default_unix_terminal_presets());
    out
}

impl Default for PromptsFile {
    fn default() -> Self {
        let mut prompts = default_agent_presets();
        prompts.extend(default_terminal_presets());
        Self {
            schema_version: CURRENT_PROMPTS_SCHEMA_VERSION,
            prompts,
        }
    }
}

fn default_version() -> u32 {
    1
}

/// 判定一条旧版 (`schema_version < 3`) 条目是否属于"用户从未手工编辑过的历史出厂预设"。
/// 仅当 `shortcut.is_none()`、`name == id` 且 `(id, content)` 精确命中 v1/v2 出厂快照时才视为未修改预设,
/// 可在升级 v3 时安全替换为新一代预设;任何被用户改过名称、内容、快捷键或用户自建的条目均 100% 保留。
fn is_unmodified_legacy_stock(entry: &PromptEntry) -> bool {
    if entry.shortcut.is_some() || entry.name != entry.id {
        return false;
    }
    const LEGACY_STOCK: &[(&str, &str)] = &[
        // v1 Agent 出厂预设
        (
            "explain",
            "Explain this code, focusing on the non-obvious parts:\n{{cursor}}",
        ),
        (
            "fix-error",
            "This throws an error. Diagnose root cause and fix.\n\nERROR:\n{{cursor}}\n\nCODE:\n",
        ),
        (
            "tests",
            "Write focused unit tests covering edge cases. Use the project's existing framework:\n{{cursor}}",
        ),
        (
            "review",
            "Review this code for bugs, performance issues, and idiom violations. Be specific:\n{{cursor}}",
        ),
        (
            "refactor",
            "Refactor for clarity and maintainability. Keep behavior identical, no scope creep:\n{{cursor}}",
        ),
        (
            "commit-msg",
            "Write a concise conventional-commits message for the staged diff. Format: <type>: <subject> with optional body. Type one of feat/fix/refactor/docs/test/chore/perf/ci. Diff:\n{{cursor}}",
        ),
        (
            "create-pr",
            "Draft a pull request title (under 70 chars) and a body with ## Summary (3 bullets) and ## Test plan (checklist). Context:\n{{cursor}}",
        ),
        (
            "plan",
            "Plan the implementation step by step BEFORE coding. List: files to touch, risks, validation strategy. Don't write code yet.\n{{cursor}}",
        ),
        (
            "security",
            "Review for security issues: injection, secrets, unsafe input handling, auth/authz, OWASP Top 10. Be specific about each finding.\n{{cursor}}",
        ),
        (
            "docs",
            "Add concise doc comments explaining the WHY (not the WHAT). Skip obvious lines:\n{{cursor}}",
        ),
        // v2 单行 fleet-* 出厂预设(v3 升级为结构化多行)
        (
            "fleet-slice",
            "Use vibeterm fleet (Swarm Slice): decompose this goal into non-overlapping file slices, spawn parallel isolated worktree workers with fast scoped quiet --verify gates (workers decide reversible details autonomously without interactive questions and report PASS/ISSUES/BLOCKED with evidence), then review diffs, merge, run full verification once, and cleanup --done. Goal: {{cursor}}",
        ),
        (
            "fleet-arena",
            "Use vibeterm fleet (Multi-Model Arena): spawn 2-3 isolated worktree workers across different installed --agent vendors on this exact same brief with a fast --verify gate. Score each candidate's diff and verification result against concrete engineering criteria, pick the cleanest base, graft any superior edge-case handling from the others, run final verification, and cleanup. Brief: {{cursor}}",
        ),
        (
            "fleet-interrogate",
            "Use vibeterm fleet (Adversarial Interrogate): spawn 1-2 isolated worktree reviewers using a different --agent vendor from yourself to try breaking the current changes. Only keep findings proven by a real failing test, repro command, or concrete error output (drop hypothetical or style nits), verify survivors yourself, report the proven defects, and cleanup. Target scope: {{cursor}}",
        ),
        // v1/v2 Terminal 出厂预设(含 Unix 与 Windows 变体)
        ("claude-yolo", "claude --dangerously-skip-permissions{{cursor}}"),
        (
            "codex-auto",
            "codex --sandbox workspace-write --ask-for-approval never{{cursor}}",
        ),
        (
            "codex-yolo",
            "codex --dangerously-bypass-approvals-and-sandbox{{cursor}}",
        ),
        ("aider-arch", "aider --architect{{cursor}}"),
        ("gemini", "gemini{{cursor}}"),
        ("git-status", "git status -sb{{cursor}}"),
        ("git-diff", "git diff{{cursor}}"),
        ("git-log", "git log --oneline -20{{cursor}}"),
        ("git-commit-all", "git add -A && git commit -m \"{{cursor}}\""),
        (
            "git-commit-all",
            "git add -A; if ($?) { git commit -m \"{{cursor}}\" }",
        ),
        ("git-worktree", "git worktree add ../{{cursor}} -b {{cursor}}"),
        ("port-find", "lsof -i :{{cursor}}"),
        ("port-find", "Get-NetTCPConnection -LocalPort {{cursor}}"),
        ("port-kill", "kill -9 $(lsof -ti:{{cursor}})"),
        (
            "port-kill",
            "Get-NetTCPConnection -LocalPort {{cursor}} | ForEach-Object { Stop-Process -Id $_.OwningProcess -Force }",
        ),
        ("ps-grep", "ps aux | grep {{cursor}}"),
        (
            "ps-grep",
            "Get-Process | Where-Object Name -like \"*{{cursor}}*\"",
        ),
        ("tail-log", "tail -f {{cursor}}"),
        ("tail-log", "Get-Content -Wait {{cursor}}"),
        ("grep-rn", "grep -rn \"{{cursor}}\" ."),
        (
            "grep-rn",
            "Select-String -Path * -Pattern \"{{cursor}}\" -Recurse",
        ),
        ("find-name", "find . -name \"*{{cursor}}*\""),
        (
            "find-name",
            "Get-ChildItem -Recurse -Filter \"*{{cursor}}*\"",
        ),
    ];
    LEGACY_STOCK
        .iter()
        .any(|(id, content)| entry.id == *id && entry.content == *content)
}

impl PromptsFile {
    /// 将旧版 `schema_version < 3` 的用户 `prompts.toml` 无损升级到 v3:
    /// - 100% 保留用户自建或手工改过的任何 Agent / Terminal 条目(置于各自类别最前,且若同 ID 已由用户改写则不覆盖);
    /// - 自动清理从未改过的 v1/v2 陈旧出厂预设(如 `aider-arch`、`gemini`、双占位符 bug 的 `git-worktree` 及早期简陋模板),
    ///   换代为 v3 全套 SOTA Agent 工程模板与四大 AI CLI + 跨平台终端预设;
    /// - 升级后写入 `schema_version = 3`,此后用户主动删除任何内置预设均不会再次塞回。
    fn migrate_in_place(&mut self) -> bool {
        if self.schema_version >= CURRENT_PROMPTS_SCHEMA_VERSION {
            return false;
        }

        let mut custom_agents = Vec::new();
        let mut custom_terminals = Vec::new();
        for entry in self.prompts.drain(..) {
            if is_unmodified_legacy_stock(&entry) {
                continue;
            }
            match entry.kind {
                PromptKind::Agent => custom_agents.push(entry),
                PromptKind::Terminal => custom_terminals.push(entry),
            }
        }

        let mut migrated = Vec::new();
        migrated.extend(custom_agents);
        for preset in default_agent_presets() {
            if !migrated.iter().any(|p| p.id == preset.id) {
                migrated.push(preset);
            }
        }
        migrated.extend(custom_terminals);
        for preset in default_terminal_presets() {
            if !migrated.iter().any(|p| p.id == preset.id) {
                migrated.push(preset);
            }
        }

        self.prompts = migrated;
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
        // 所有内置预设最多只含一个 {{cursor}},杜绝多占位符剥离后残留悬空参数
        for entry in PromptsFile::default().prompts {
            assert!(
                entry.content.matches("{{cursor}}").count() <= 1,
                "preset {} must not contain multiple {{{{cursor}}}} markers",
                entry.id
            );
        }
    }

    #[test]
    fn en_locale_agent_contents_match_rust_defaults_exactly() {
        let en_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../web/packages/ui-core/src/i18n/locales/en.json");
        let raw = std::fs::read_to_string(&en_path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", en_path.display()));
        let map: std::collections::BTreeMap<String, String> =
            serde_json::from_str(&raw).expect("valid en.json");
        for preset in default_agent_presets() {
            let content_key = format!("prompts.preset.{}.content", preset.id);
            let name_key = format!("prompts.preset.{}.name", preset.id);
            assert!(map.contains_key(&name_key), "en.json missing {name_key}");
            let en_content = map
                .get(&content_key)
                .unwrap_or_else(|| panic!("en.json missing {content_key}"));
            assert_eq!(
                &preset.content, en_content,
                "prompts.rs default content for {} drifted from en.json",
                preset.id
            );
        }
        for preset in default_terminal_presets() {
            let name_key = format!("prompts.preset.{}.name", preset.id);
            assert!(
                map.contains_key(&name_key),
                "en.json missing terminal preset {name_key}"
            );
        }
    }

    #[test]
    fn legacy_v1_and_v2_migrate_to_v3_preserving_user_customizations_and_respecting_deletions() {
        let mut legacy = PromptsFile {
            schema_version: 2,
            prompts: vec![
                // 用户自建 Agent prompt → 必须保留
                PromptEntry {
                    id: "my-custom".into(),
                    name: "My Custom".into(),
                    content: "Custom multi-line\nprompt {{cursor}}".into(),
                    kind: PromptKind::Agent,
                    shortcut: None,
                },
                // 用户改写过的旧内置 review → 必须保留
                PromptEntry {
                    id: "review".into(),
                    name: "Team Review".into(),
                    content: "Check our internal team conventions:\n{{cursor}}".into(),
                    kind: PromptKind::Agent,
                    shortcut: None,
                },
                // 从未改过的旧 v1 explain / aider-arch / gemini / v2 单行 fleet-slice → 应被清理换代
                agent_preset(
                    "explain",
                    "Explain this code, focusing on the non-obvious parts:\n{{cursor}}",
                ),
                agent_preset(
                    "fleet-slice",
                    "Use vibeterm fleet (Swarm Slice): decompose this goal into non-overlapping file slices, spawn parallel isolated worktree workers with fast scoped quiet --verify gates (workers decide reversible details autonomously without interactive questions and report PASS/ISSUES/BLOCKED with evidence), then review diffs, merge, run full verification once, and cleanup --done. Goal: {{cursor}}",
                ),
                term_preset("aider-arch", "aider --architect{{cursor}}"),
                term_preset("gemini", "gemini{{cursor}}"),
                // 用户改写过参数的 git-status → 必须保留且不被默认覆盖
                term_preset("git-status", "git status --long{{cursor}}"),
            ],
        };

        assert!(legacy.migrate_in_place());
        assert_eq!(legacy.schema_version, CURRENT_PROMPTS_SCHEMA_VERSION);

        // 用户自建与改写项完整保留
        assert_eq!(legacy.prompts[0].id, "my-custom");
        assert_eq!(legacy.prompts[1].id, "review");
        assert_eq!(legacy.prompts[1].name, "Team Review");
        let git_status = legacy
            .prompts
            .iter()
            .find(|p| p.id == "git-status")
            .expect("git-status preserved");
        assert_eq!(git_status.content, "git status --long{{cursor}}");

        // 陈旧未改过的预设已被清理
        assert!(!legacy.prompts.iter().any(|p| p.id == "explain"));
        assert!(!legacy.prompts.iter().any(|p| p.id == "aider-arch"));
        assert!(!legacy.prompts.iter().any(|p| p.id == "gemini"));

        // 新一代 v3 Agent 与四大厂商 CLI 预设均已就位,且 fleet-slice 已升级为多行版
        for expected in [
            "grill-align",
            "eng-arch-plan",
            "empirical-research",
            "design-principles",
            "project-goals",
            "repro-root-cause",
            "tdd-vertical",
            "subtract-refactor",
            "unslop-ui",
            "redline-audit",
            "overnight-loop",
            "encode-lesson",
            "fleet-slice",
            "fleet-arena",
            "fleet-interrogate",
            "claude-auto",
            "claude-resume",
            "codex-auto",
            "codex-resume",
            "agy-auto",
            "agy-resume",
            "grok-auto",
            "grok-resume",
        ] {
            assert!(
                legacy.prompts.iter().any(|p| p.id == expected),
                "missing migrated v3 preset {expected}"
            );
        }
        let fleet_slice = legacy
            .prompts
            .iter()
            .find(|p| p.id == "fleet-slice")
            .unwrap();
        assert!(fleet_slice.content.contains('\n'));

        // 用户在 v3 下主动删掉某条预设后再次加载迁移,不得重新塞回
        legacy.prompts.retain(|p| p.id != "fleet-arena");
        assert!(!legacy.migrate_in_place());
        assert!(!legacy.prompts.iter().any(|p| p.id == "fleet-arena"));
    }
}
