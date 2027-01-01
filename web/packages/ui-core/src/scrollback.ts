// G5:会话 scrollback best-effort 恢复。
//
// 🟢 零侵入:序列化的终端缓冲按 "taskId:slotId" 键存 VibeTerm 自己的 scrollback.json。
// 重启后每个 task/slot 的终端重建时回放旧缓冲(纯展示;旧 shell 进程已不在)。
// 布局 / cwd 本就由 tasks.json 持久化,这里只补"看得见的历史"。
//
// 设计:
//   - loadSavedScrollback():启动读一次,缓存在内存。
//   - takeScrollback(key):取出并**消费一次**(防同一会话内 re-mount 重复回放)。
//   - registerScrollbackSnapshot(key, fn):每个活终端注册一个序列化函数。
//   - startScrollbackAutosave():定时 + pagehide/beforeunload 收集全部 → 落盘。
import * as ipc from "./ipc";

let saved: Record<string, string> | null = null;
const snapshotFns = new Map<string, () => string>();
const cachedSnapshots = new Map<string, string>();
const dirtyKeys = new Set<string>();
let structureDirty = false;
let hasPersistedData = false;

const SCROLLBACK_MAX_BYTES = 256 * 1024;
const ENCODER = new TextEncoder();

/** 启动加载一次(失败降级为空,不报错)。 */
export async function loadSavedScrollback(): Promise<void> {
  try {
    saved = await ipc.loadScrollback();
    hasPersistedData = Object.keys(saved).length > 0;
  } catch {
    saved = {};
  }
}

/** 回放分隔线:写在恢复的历史与新会话首个 prompt 之间(dim 样式)。 */
export const RESTORE_SEPARATOR = "\r\n\x1b[2m──── session restored ────\x1b[0m\r\n";

const RESTORE_MARKER_TEXT = "──── session restored ────";

// 仅用于"可见文本"比较:剥 SGR/CSI 与 OSC 序列(不改写回放数据本身)。
const ESC_SEQ = /\x1b(?:\[[0-9;:?]*[A-Za-z]|\][^\x07\x1b]*(?:\x07|\x1b\\))/g;
const visibleText = (line: string) => line.replace(ESC_SEQ, "");

// 剥掉历史快照里上次重启留下的回放痕迹,防止逐次重启无限累积:
//   1. 分隔线整行移除(SerializeAddon 往返后 SGR 前后缀不固定,按可见文本匹配);
//   2. 紧跟分隔线的一行若与上一保留行可见文本相同(= 上次"重启即关闭"会话只留下
//      一条裸 prompt),去重——只看分隔线后第一行,真实历史里的重复输出不受影响。
// 被丢弃行上的 SGR(\x1b[2m / \x1b[0m)成对消失,样式状态不残破。
function stripRestoreArtifacts(raw: string): string {
  const lines = raw.split("\r\n");
  const out: string[] = [];
  let afterMarker = false;
  for (const line of lines) {
    if (visibleText(line).includes(RESTORE_MARKER_TEXT)) {
      afterMarker = true;
      continue;
    }
    const isDupPrompt =
      afterMarker &&
      out.length > 0 &&
      visibleText(line) === visibleText(out[out.length - 1]);
    afterMarker = false;
    if (!isDupPrompt) out.push(line);
  }
  return out.join("\r\n");
}

/** 读取 key 对应的 scrollback,**不消费**。配合 commitScrollback 用:
 * spawn 成功且组件仍存活后才 commit——若在 peek 与 spawn 之间组件被卸载,
 * 内容保留给下次挂载,不会"消费了却没人看到"地永久丢失。
 * 返回前剥掉历史里的旧分隔线与重启残留(新分隔线由调用方在回放后追加一条)。 */
export function peekScrollback(key: string): string | null {
  if (!saved) return null;
  const raw = saved[key];
  return raw ? stripRestoreArtifacts(raw) : null;
}

/** 消费 key 对应的 scrollback(防同一会话内 re-mount 重复回放)。 */
export function commitScrollback(key: string): void {
  if (saved) delete saved[key];
}

/** 标记某终端产生过新输出,需要在下次自动保存周期重新序列化。 */
export function markScrollbackDirty(key: string): void {
  dirtyKeys.add(key);
}

/** 任务列表变更时清理已关闭任务的缓存快照(含冷启动尚未消费的 saved 项),防止已删任务残留在 scrollback.json。 */
export function pruneScrollbackForTasks(aliveTaskIds: Set<number>): void {
  let removed = false;
  for (const key of [...cachedSnapshots.keys()]) {
    const colon = key.indexOf(":");
    const tid = colon > 0 ? Number(key.slice(0, colon)) : NaN;
    if (!Number.isFinite(tid) || !aliveTaskIds.has(tid)) {
      cachedSnapshots.delete(key);
      dirtyKeys.delete(key);
      removed = true;
    }
  }
  if (saved) {
    for (const key of Object.keys(saved)) {
      const colon = key.indexOf(":");
      const tid = colon > 0 ? Number(key.slice(0, colon)) : NaN;
      if (!Number.isFinite(tid) || !aliveTaskIds.has(tid)) {
        delete saved[key];
        removed = true;
      }
    }
  }
  if (removed) structureDirty = true;
}

/** 注册一个终端的序列化函数(返回注销函数)。 */
export function registerScrollbackSnapshot(key: string, fn: () => string): () => void {
  snapshotFns.set(key, fn);
  dirtyKeys.add(key);
  structureDirty = true;
  return () => {
    if (snapshotFns.get(key) === fn) {
      // 组件卸载(如百任务 LRU 虚拟化淘汰)前若存在未落盘脏数据,先冻结一份最新快照到内存缓存
      if (dirtyKeys.has(key)) {
        try {
          const data = truncateScrollbackTail(stripThemeOsc(fn()));
          if (data.trim().length > 0) cachedSnapshots.set(key, data);
          else cachedSnapshots.delete(key);
        } catch {
          /* ignore */
        }
        dirtyKeys.delete(key);
        structureDirty = true;
      }
      snapshotFns.delete(key);
    }
  };
}

// 剥离 OSC 10/11/12(主题前景/背景/光标色),防换主题后回放串色(对齐红线:配色按数据排查)。
function stripThemeOsc(s: string): string {
  return s.replace(/\x1b\](1[012]);[^\x07\x1b]*(?:\x07|\x1b\\)/g, "");
}

/**
 * 把超长 scrollback 裁到尾部 <= maxBytes(UTF-8 字节),并对齐到换行或完整转义序列边界,
 * 避免后端按裸字节截断切在 CSI/OSC 序列中间导致恢复后出现残缺控制码。
 */
function truncateScrollbackTail(data: string, maxBytes = SCROLLBACK_MAX_BYTES): string {
  // 快速路径:UTF-16 长度 × 3 <= maxBytes 时 UTF-8 必不超限
  if (data.length * 3 <= maxBytes) return data;
  if (ENCODER.encode(data).byteLength <= maxBytes) return data;

  let lo = 0;
  let hi = data.length;
  while (lo < hi) {
    const mid = (lo + hi) >>> 1;
    if (ENCODER.encode(data.slice(mid)).byteLength > maxBytes) lo = mid + 1;
    else hi = mid;
  }
  let start = lo;
  // 避免落在 UTF-16 低代理项上
  if (start < data.length) {
    const code = data.charCodeAt(start);
    if (code >= 0xdc00 && code <= 0xdfff) start++;
  }
  // 优先对齐到下一个换行符之后(最稳妥:完整行起点,不切在 CSI/OSC 中间)
  const nextNl = data.indexOf("\n", start);
  if (nextNl >= 0 && nextNl + 1 < data.length) {
    return data.slice(nextNl + 1);
  }
  // 单行超长无换行:若切在未闭合 CSI/OSC 序列中间,跳过残余序列
  const prevEsc = data.lastIndexOf("\x1b", start);
  if (prevEsc >= 0) {
    const fragment = data.slice(prevEsc, start);
    const inCsi = fragment.startsWith("\x1b[") && !/^\x1b\[[0-9;:?]*[ -/]*[@-~]/.test(fragment);
    const inOsc = fragment.startsWith("\x1b]") && !/^\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)/.test(fragment);
    if (inCsi) {
      const m = /^[0-9;:?]*[ -/]*[@-~]/.exec(data.slice(start));
      if (m) start += m[0].length;
    } else if (inOsc) {
      const m = /^[^\x07\x1b]*(?:\x07|\x1b\\)/.exec(data.slice(start));
      if (m) start += m[0].length;
    }
  }
  return data.slice(start);
}

function collectEntries(): { key: string; data: string }[] {
  for (const key of [...dirtyKeys]) {
    const fn = snapshotFns.get(key);
    dirtyKeys.delete(key);
    if (!fn) continue;
    try {
      const data = truncateScrollbackTail(stripThemeOsc(fn()));
      if (data.trim().length > 0) {
        cachedSnapshots.set(key, data);
      } else {
        cachedSnapshots.delete(key);
      }
    } catch {
      /* 单个终端序列化失败不影响其余 */
    }
  }
  const out: { key: string; data: string }[] = [];
  for (const [key, data] of cachedSnapshots) {
    out.push({ key, data });
  }
  // 保留冷启动读入但因 >12 任务 LRU 虚拟化或延迟挂载尚未实例化消费的 saved 快照,
  // 防止首次全量原子写 save_scrollback 时将第 13..N 个任务的持久化历史清空。
  if (saved) {
    for (const [key, raw] of Object.entries(saved)) {
      if (!cachedSnapshots.has(key) && raw && raw.trim().length > 0) {
        out.push({ key, data: raw });
      }
    }
  }
  return out;
}

let timer: ReturnType<typeof setInterval> | null = null;

/** 立即将当前所有活终端的 scrollback 落盘(无脏数据时 0 序列化、0 IPC 写盘)。 */
export async function flushScrollbackNow(): Promise<void> {
  if (dirtyKeys.size === 0 && !structureDirty) {
    return;
  }
  structureDirty = false;
  const e = collectEntries();
  if (e.length > 0) {
    hasPersistedData = true;
    await ipc.saveScrollback(e).catch(() => {});
  } else if (hasPersistedData) {
    // 全部任务关闭后清空 scrollback.json,不残留已删除任务的历史
    hasPersistedData = false;
    await ipc.saveScrollback([]).catch(() => {});
  }
}

/** 启动定期 + 退出前自动保存 scrollback(幂等,重复调用无副作用)。 */
export function startScrollbackAutosave(intervalMs = 20000): void {
  if (timer) return;
  const flush = () => {
    void flushScrollbackNow();
  };
  timer = setInterval(flush, intervalMs);
  window.addEventListener("pagehide", flush);
  window.addEventListener("beforeunload", flush);
}
