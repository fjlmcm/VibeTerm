// 14 语 i18n —— locales/*.json 自动发现,en 为权威 fallback。
//
// 加语言 = 往 locales/ 丢一个 json + 在 LANG_META 补一行
//   (母语显示名 + navigator.language 匹配前缀)。其余代码不用动。
// 缺 key fallback en;再缺显示 key 本身。响应式:setLang 触发 t() 重渲染。

import { createSignal } from "solid-js";
import { setMenuLang } from "../ipc";

// Vite glob:构建时内联所有 locale JSON(path → default export)
const modules = import.meta.glob<Record<string, string>>("./locales/*.json", {
  eager: true,
  import: "default",
});

const localeOf = (p: string): string =>
  p.slice(p.lastIndexOf("/") + 1).replace(".json", "");

const DICTS: Record<string, Record<string, string>> = {};
for (const [p, dict] of Object.entries(modules)) {
  DICTS[localeOf(p)] = dict;
}

export type Lang = string;
const DEFAULT_LANG = "en";

// 母语显示名 + navigator.language 匹配标签(全小写)。
// match 同时含完整 tag(zh-tw)与主语言(zh);detectInitialLang 先完整 tag 后主语言,
// 这样 zh-TW/zh-HK 落繁体,其余 zh-* 落简体。加语言时补一行即可。
const LANG_META: Record<string, { name: string; match: string[] }> = {
  "zh-CN": { name: "简体中文", match: ["zh-cn", "zh-hans", "zh-sg", "zh-my", "zh"] },
  "zh-Hant": { name: "繁體中文", match: ["zh-tw", "zh-hk", "zh-mo", "zh-hant"] },
  en: { name: "English", match: ["en"] },
  ja: { name: "日本語", match: ["ja"] },
  ko: { name: "한국어", match: ["ko"] },
  vi: { name: "Tiếng Việt", match: ["vi"] },
  id: { name: "Bahasa Indonesia", match: ["id", "in"] },
  es: { name: "Español", match: ["es"] },
  "pt-BR": { name: "Português", match: ["pt-br", "pt"] },
  de: { name: "Deutsch", match: ["de"] },
  fr: { name: "Français", match: ["fr"] },
  it: { name: "Italiano", match: ["it"] },
  ru: { name: "Русский", match: ["ru"] },
  tr: { name: "Türkçe", match: ["tr"] },
};

// 显示顺序:常用优先
const PREFERRED = [
  "zh-CN", "zh-Hant", "en", "ja", "ko", "vi", "id",
  "es", "pt-BR", "de", "fr", "it", "ru", "tr",
];

/** 已加载且有显示名的语言,按 PREFERRED 排序(给语言选择器用) */
export const LANGS: Lang[] = Object.keys(DICTS)
  .filter((l) => l in LANG_META)
  .sort((a, b) => {
    const ia = PREFERRED.indexOf(a);
    const ib = PREFERRED.indexOf(b);
    return (ia === -1 ? 999 : ia) - (ib === -1 ? 999 : ib);
  });

/** locale → 母语显示名 */
export const LANG_NAMES: Record<string, string> = Object.fromEntries(
  LANGS.map((l) => [l, LANG_META[l]?.name ?? l]),
);

const STORAGE_KEY = "vibeterm-lang";

function detectInitialLang(): Lang {
  // 1. 用户手动选择(持久化)优先
  try {
    const saved = localStorage.getItem(STORAGE_KEY);
    if (saved && DICTS[saved]) return saved;
  } catch {
    // localStorage 不可用(隐私模式等)→ 跳过
  }
  // 2. navigator.language:先完整 tag(zh-tw),后主语言(zh)
  const sys = (navigator.language || "en").toLowerCase();
  const primary = sys.split("-")[0];
  for (const l of PREFERRED) {
    if (DICTS[l] && LANG_META[l]?.match.includes(sys)) return l;
  }
  for (const l of PREFERRED) {
    if (DICTS[l] && LANG_META[l]?.match.includes(primary)) return l;
  }
  return DICTS[DEFAULT_LANG] ? DEFAULT_LANG : LANGS[0] ?? DEFAULT_LANG;
}

const initialLang = detectInitialLang();
const [lang, setLangSignal] = createSignal<Lang>(initialLang);

export const currentLang = lang;

// 同步顶栏菜单语言(仅 macOS 重建 NSMenu;其他平台后端 noop)
// 非 Tauri 上下文 invoke 会 reject,catch 兜底即可
function syncMenuLang(l: Lang) {
  void setMenuLang(l).catch(() => {});
}

// 启动时同步一次 — 让后端 menu_lang 跟前端初始语言一致
syncMenuLang(initialLang);

// 跨窗口同步:主窗切换语言写 localStorage 后,浮窗通过 storage 事件即时切换
if (typeof window !== "undefined") {
  window.addEventListener("storage", (e) => {
    if (e.key === STORAGE_KEY || e.key === null) {
      const next = e.newValue && DICTS[e.newValue] ? e.newValue : detectInitialLang();
      setLangSignal(next);
    }
  });
}

export function setLang(l: Lang) {
  setLangSignal(l);
  try {
    localStorage.setItem(STORAGE_KEY, l);
  } catch {
    // 忽略持久化失败
  }
  syncMenuLang(l);
}

/** 翻译 + 简单插值。响应式:语言变化触发重渲染 */
export function t(key: string, params?: Record<string, string | number>): string {
  const l = lang();
  let raw = DICTS[l]?.[key] ?? DICTS[DEFAULT_LANG]?.[key] ?? key;
  if (params) {
    for (const [k, v] of Object.entries(params)) {
      raw = raw.replace(new RegExp(`\\{${k}\\}`, "g"), () => String(v));
    }
  }
  return raw;
}

/** 查 i18n key, 不存在则返回 fallback (不会返回 key 本身). 用于 prompt preset name. */
export function tOr(key: string, fallback: string): string {
  const l = lang();
  return DICTS[l]?.[key] ?? DICTS[DEFAULT_LANG]?.[key] ?? fallback;
}

const PRESET_CATEGORY_MAP: Record<string, string> = {
  // Agent — 对齐与立项
  "grill-align": "prompts.cat.align",
  "eng-arch-plan": "prompts.cat.align",
  "empirical-research": "prompts.cat.align",
  "design-principles": "prompts.cat.align",
  "project-goals": "prompts.cat.align",
  // Agent — 深潜与实现
  "repro-root-cause": "prompts.cat.build",
  "tdd-vertical": "prompts.cat.build",
  "subtract-refactor": "prompts.cat.build",
  "unslop-ui": "prompts.cat.build",
  // Agent — 审计与巡航
  "redline-audit": "prompts.cat.audit",
  "overnight-loop": "prompts.cat.audit",
  "encode-lesson": "prompts.cat.audit",
  // Agent — 军团编排
  "fleet-slice": "prompts.cat.fleet",
  "fleet-arena": "prompts.cat.fleet",
  "fleet-interrogate": "prompts.cat.fleet",
  // Terminal — 四大 AI CLI
  "claude-auto": "prompts.cat.cli",
  "claude-resume": "prompts.cat.cli",
  "codex-auto": "prompts.cat.cli",
  "codex-yolo": "prompts.cat.cli",
  "codex-resume": "prompts.cat.cli",
  "agy-auto": "prompts.cat.cli",
  "agy-resume": "prompts.cat.cli",
  "grok-auto": "prompts.cat.cli",
  "grok-resume": "prompts.cat.cli",
  // Terminal — Git
  "git-status": "prompts.cat.git",
  "git-diff": "prompts.cat.git",
  "git-log": "prompts.cat.git",
  "git-commit-all": "prompts.cat.git",
  "git-worktree": "prompts.cat.git",
  // Terminal — 系统排障与检索
  "port-find": "prompts.cat.ops",
  "port-kill": "prompts.cat.ops",
  "ps-grep": "prompts.cat.ops",
  "tail-log": "prompts.cat.ops",
  "grep-rn": "prompts.cat.ops",
  "find-name": "prompts.cat.ops",
};

/** 内置预设在当前语言下的默认标题(不存在则返回 undefined)。 */
export function promptStockName(id: string): string | undefined {
  const key = `prompts.preset.${id}.name`;
  const l = lang();
  return DICTS[l]?.[key] ?? DICTS[DEFAULT_LANG]?.[key];
}

/** 内置预设在当前语言下的默认正文(不存在则返回 undefined)。 */
export function promptStockContent(id: string): string | undefined {
  const key = `prompts.preset.${id}.content`;
  const l = lang();
  return DICTS[l]?.[key] ?? DICTS[DEFAULT_LANG]?.[key];
}

/**
 * prompt 显示名 — 若用户在设置中自定义了不同于 id 的名称则优先使用用户名称;
 * 否则查内置 i18n key `prompts.preset.<id>.name`,找不到再 fallback 到 entry.name。
 */
export function promptDisplayName(entry: { id: string; name: string }): string {
  const trimmed = entry.name.trim();
  if (trimmed && trimmed !== entry.id) {
    return entry.name;
  }
  return tOr(`prompts.preset.${entry.id}.name`, entry.name || entry.id);
}

/**
 * prompt 实际写入 PTY 的内容 — 若内置预设的 content 未被用户改过(仍等于权威英文默认串),
 * 则按当前 UI 语言返回本地化模板;若用户已在设置或 prompts.toml 中自定义修改,则忠实使用用户内容。
 */
export function promptDisplayContent(entry: { id: string; content: string }): string {
  const stockEn = DICTS[DEFAULT_LANG]?.[`prompts.preset.${entry.id}.content`];
  if (stockEn !== undefined && entry.content !== stockEn) {
    return entry.content;
  }
  return tOr(`prompts.preset.${entry.id}.content`, entry.content);
}

/** prompt 所属分类标签(内置预设按工作流阶段分类,用户自建项标记为自定义)。 */
export function promptCategoryLabel(entry: { id: string }): string {
  const catKey = PRESET_CATEGORY_MAP[entry.id] ?? "prompts.cat.custom";
  return tOr(catKey, "");
}
