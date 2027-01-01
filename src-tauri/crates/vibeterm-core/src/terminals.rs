//! 终端注册表 — 管理活的 Terminal 实例的生命周期(Rust 是 truth)
//!
//!   - 单调递增 TerminalId
//!   - Mutex<HashMap<_, Arc<Terminal>>> 包裹(并发 IPC 命令安全);阻塞 I/O(write)
//!     先 clone Arc 释放 map 锁再做,一个终端的 PTY 输入队列满不会卡住其他终端的
//!     spawn / close / resize
//!   - close 时 Terminal 自动走 Drop 路径(最后一个 Arc 释放时)

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use vibeterm_ipc::TerminalId;
use vibeterm_pty::sinks::{TailSink, TailSinkHandle};
use vibeterm_pty::{ChunkSink, SinkId, SpawnOpts, Terminal};

/// 每行最多 80 字符;够给 UI 截断显示,超过部分以「…」结尾。
const TAIL_MAX_CHARS: usize = 80;

#[derive(thiserror::Error, Debug)]
pub enum TerminalRegistryError {
    #[error("terminal not found: {0}")]
    NotFound(TerminalId),
    #[error("spawn failed: {0}")]
    SpawnFailed(#[from] vibeterm_pty::PtyError),
    #[error("registry poisoned")]
    Poisoned,
}

pub struct TerminalRegistry {
    next_id: Mutex<TerminalId>,
    terminals: Mutex<HashMap<TerminalId, Arc<Terminal>>>,
    /// 任务名下状态行:每个 terminal 一个 TailSinkHandle,
    /// spawn 时 attach 一个 TailSink,后续读末行非空可见文本用。
    tail_handles: Mutex<HashMap<TerminalId, TailSinkHandle>>,
}

impl Default for TerminalRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalRegistry {
    pub fn new() -> Self {
        Self {
            next_id: Mutex::new(0),
            terminals: Mutex::new(HashMap::new()),
            tail_handles: Mutex::new(HashMap::new()),
        }
    }

    /// Spawn 新 PTY,返回新分配的 TerminalId。chunk sink 由调用方提供。
    pub fn spawn<S: ChunkSink>(
        &self,
        opts: SpawnOpts,
        sink: S,
    ) -> Result<TerminalId, TerminalRegistryError> {
        let id = {
            let mut n = self
                .next_id
                .lock()
                .map_err(|_| TerminalRegistryError::Poisoned)?;
            let id = *n;
            *n = n.wrapping_add(1);
            id
        };
        let term = Terminal::spawn(opts, sink)?;
        // 额外挂一个 TailSink:跟踪末行可见文本,供 UI "任务名下状态行" 渲染。
        let (tail_sink, tail_handle) = TailSink::new(TAIL_MAX_CHARS);
        let _tail_sink_id = term.add_sink(tail_sink);
        self.terminals
            .lock()
            .map_err(|_| TerminalRegistryError::Poisoned)?
            .insert(id, Arc::new(term));
        if let Ok(mut map) = self.tail_handles.lock() {
            map.insert(id, tail_handle);
        }
        tracing::info!(terminal_id = id, "pty spawned");
        Ok(id)
    }

    /// 查表 clone `Arc<Terminal>` 后立刻释放 map 锁,避免持 registry 锁调任何 Terminal 方法
    /// (防 `terminals -> Terminal 内部锁` 成环,也防单个终端阻塞拖住其它终端)。
    fn get_terminal(&self, id: TerminalId) -> Result<Arc<Terminal>, TerminalRegistryError> {
        self.terminals
            .lock()
            .map_err(|_| TerminalRegistryError::Poisoned)?
            .get(&id)
            .cloned()
            .ok_or(TerminalRegistryError::NotFound(id))
    }

    /// 写 PTY stdin。阻塞 I/O:前台进程不读 stdin 且输入队列满时 write_all 会挂住,
    /// 所以只在 map 锁内取 Arc,写在锁外做;调用方应在 blocking 线程上调用。
    pub fn write(&self, id: TerminalId, data: &[u8]) -> Result<(), TerminalRegistryError> {
        let t = self.get_terminal(id)?;
        t.write(data)?;
        Ok(())
    }

    /// 调整终端尺寸(幂等:同尺寸 no-op,见 `Terminal::resize`)。
    pub fn resize(
        &self,
        id: TerminalId,
        rows: u16,
        cols: u16,
    ) -> Result<(), TerminalRegistryError> {
        let t = self.get_terminal(id)?;
        t.resize(rows, cols)?;
        Ok(())
    }

    pub fn close(&self, id: TerminalId) -> Result<(), TerminalRegistryError> {
        // 先 remove 出 Arc 并立刻释放 terminals 锁,再清 tail_handles 与 drop Terminal
        // (Terminal::drop 会发信号/启线程,不得在 registry 锁内执行)。
        let removed = {
            let mut map = self
                .terminals
                .lock()
                .map_err(|_| TerminalRegistryError::Poisoned)?;
            map.remove(&id)
        };
        match removed {
            Some(term) => {
                if let Ok(mut t) = self.tail_handles.lock() {
                    t.remove(&id);
                }
                drop(term);
                tracing::info!(terminal_id = id, "pty closed (drop)");
                Ok(())
            }
            None => Err(TerminalRegistryError::NotFound(id)),
        }
    }

    /// 关闭所有存活终端(app 退出时统一回收 PTY 子进程)。
    /// 先 drain 全部 Arc 并释放 registry 锁,再 drop Terminal,避免持锁触发 drop 信号逻辑。
    pub fn close_all(&self) {
        let drained: Vec<Arc<Terminal>> = match self.terminals.lock() {
            Ok(mut map) => map.drain().map(|(_, t)| t).collect(),
            Err(p) => p.into_inner().drain().map(|(_, t)| t).collect(),
        };
        if let Ok(mut tails) = self.tail_handles.lock() {
            tails.clear();
        }
        let count = drained.len();
        drop(drained);
        if count > 0 {
            tracing::info!(count, "pty close_all complete");
        }
    }

    /// 取 terminal 当前末行(优先进行中的当前行;否则最近完成的非空行)。
    /// 没数据 / terminal 不存在 → None。
    pub fn tail_of(&self, id: TerminalId) -> Option<String> {
        let map = self.tail_handles.lock().ok()?;
        map.get(&id)?.snapshot()
    }

    /// 从给定终端集合中挑"最近活跃"的那个,返回它的末行。
    /// 分屏场景下 emit_tasks_changed 用这个挑该 task 下当前正在输出的那块屏的 tail,
    /// 避免只看 terminal_ids.last() 漏掉前面那些屏的更新。
    pub fn most_recent_tail(&self, ids: &[TerminalId]) -> Option<String> {
        let map = self.tail_handles.lock().ok()?;
        let mut best: Option<(u64, String)> = None;
        for id in ids {
            let Some(h) = map.get(id) else { continue };
            let ts = h.last_update_ms();
            let Some(text) = h.snapshot() else { continue };
            match &best {
                Some((cur_ts, _)) if *cur_ts >= ts => {}
                _ => best = Some((ts, text)),
            }
        }
        best.map(|(_, t)| t)
    }

    /// 把额外 sink 加到现有 terminal(浮窗 attach 用)
    pub fn attach_sink<S: ChunkSink>(
        &self,
        id: TerminalId,
        sink: S,
    ) -> Result<SinkId, TerminalRegistryError> {
        let t = self.get_terminal(id)?;
        Ok(t.add_sink(sink))
    }

    /// 取消订阅(注意:此处不删除 terminal,仅取消 chunk 推送给该 sink)
    pub fn detach_sink(
        &self,
        id: TerminalId,
        sink_id: SinkId,
    ) -> Result<(), TerminalRegistryError> {
        let t = self
            .terminals
            .lock()
            .map_err(|_| TerminalRegistryError::Poisoned)?
            .get(&id)
            .cloned();
        if let Some(t) = t {
            t.remove_sink(sink_id);
        }
        Ok(())
    }

    /// 读取 terminal 当前生效的 (rows, cols)(最近一次 resize 下发值;纯查询)。
    /// 返回 (0, 0) 表示 spawn 后尚未 resize。视图变可见时用它判断 PTY 是否已被
    /// 别的视图(浮窗)改成别的尺寸 → 不一致则本视图 buffer 已被污染,需清屏重绘。
    pub fn size(&self, id: TerminalId) -> Result<(u16, u16), TerminalRegistryError> {
        let t = self.get_terminal(id)?;
        Ok(t.size())
    }

    /// 读取 terminal 的 scrollback 快照(不订阅,纯查询)
    pub fn scrollback(&self, id: TerminalId) -> Result<Vec<u8>, TerminalRegistryError> {
        let t = self.get_terminal(id)?;
        Ok(t.scrollback_snapshot())
    }

    /// 读取 terminal 累计输出的字节总数(单调递增)。
    pub fn total_bytes(&self, id: TerminalId) -> Result<u64, TerminalRegistryError> {
        let t = self.get_terminal(id)?;
        Ok(t.total_bytes())
    }

    /// 读取自 `since_total_bytes` 之后的新增输出字节与最新累计偏移。
    pub fn scrollback_since(
        &self,
        id: TerminalId,
        since_total_bytes: u64,
    ) -> Result<(Vec<u8>, u64), TerminalRegistryError> {
        let t = self.get_terminal(id)?;
        Ok(t.scrollback_since(since_total_bytes))
    }

    pub fn count(&self) -> usize {
        self.terminals.lock().map(|m| m.len()).unwrap_or(0)
    }

    /// terminal 的 shell pid(供 agent 进程识别)
    pub fn pid_of(&self, id: TerminalId) -> Option<u32> {
        let t = self.terminals.lock().ok()?.get(&id).cloned()?;
        t.child_pid()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use vibeterm_pty::sinks::MpscSink;

    #[test]
    fn spawn_and_close() {
        let reg = TerminalRegistry::new();
        let (tx, _rx) = mpsc::channel::<Vec<u8>>();
        #[cfg(unix)]
        let (command, args) = (std::env::var("SHELL").unwrap_or("/bin/sh".into()), vec![]);
        #[cfg(windows)]
        let (command, args) = ("cmd.exe".into(), vec!["/C".into(), "exit".into()]);
        let cwd = std::env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ".".into());
        let id = reg
            .spawn(
                SpawnOpts {
                    rows: 24,
                    cols: 80,
                    cwd,
                    command,
                    args,
                    env: vec![("TERM".into(), "xterm-256color".into())],
                },
                MpscSink::new(tx),
            )
            .expect("spawn");
        assert_eq!(reg.count(), 1);
        reg.close(id).expect("close");
        assert_eq!(reg.count(), 0);
    }
}
