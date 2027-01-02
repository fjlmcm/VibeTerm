//! 后台常驻任务:config/usage/session/codex 监听、agent 识别轮询、tail/worktree 轮询、
//! 200ms status-tick。setup 时一次性启动。从 main.rs 拆出(行为不变)。

use std::sync::Arc;

use tauri::{Emitter, Manager};
use vibeterm_ipc::TerminalId;
use vibeterm_status::StatusDetector;

use crate::{
    emit_tasks_changed_coalesced, maybe_persistent_remind, notify_status_transition, now_ms,
    poll_agent_turn_for_terminal, refresh_dock_badge, validated_worktree_path, AppState,
};

pub(crate) fn start_background_tasks(app: &tauri::AppHandle) {
    // 启动 config watcher(50ms debounce)
    // statusline.toml / actions.toml 等编辑即时生效:同时发 statusline_config_changed 与 actions_changed。
    let app_h = app.clone();
    if let Ok(w) = vibeterm_config::ConfigWatcher::start(move || {
        tracing::info!("config dir changed → emit statusline_config_changed + actions_changed");
        let _ = app_h.emit("statusline_config_changed", ());
        let _ = app_h.emit("actions_changed", ());
    }) {
        // watcher 被 leak 让其活到 app 退出(简化)
        Box::leak(Box::new(w));
    }

    // Agent watch v1: Claude usage_cache.json 监听
    let app_for_usage = app.clone();
    let (usage_tx, mut usage_rx) = tokio::sync::mpsc::unbounded_channel::<
        vibeterm_agent_watch::claude::usage_cache::UsageCacheUpdate,
    >();
    vibeterm_agent_watch::claude::usage_cache::spawn_watcher(usage_tx);
    tauri::async_runtime::spawn(async move {
        while let Some(update) = usage_rx.recv().await {
            let _ = app_for_usage.emit("claude_usage_changed", &update.cache);
        }
    });

    // Agent watch v2: Claude project transcript 监听
    let app_for_session = app.clone();
    let (sess_tx, mut sess_rx) =
        tokio::sync::mpsc::unbounded_channel::<Option<vibeterm_agent_watch::ClaudeSession>>();
    vibeterm_agent_watch::claude::project::spawn_watcher(sess_tx);
    tauri::async_runtime::spawn(async move {
        while let Some(sess) = sess_rx.recv().await {
            // watcher 只刷新显示(model/ctx),不驱动完成检测。
            // 为何:这里的 ClaudeSession 来自 find_active_session_file() —— 全局 mtime 最新
            // 的会话,未必是本任务 agent 的。典型反例:同一仓库里 Claude Code 自身几百 MB 的
            // transcript,每条消息都在写 → mtime 几乎永远最新,且超限只能读末尾 stop_reason。
            // 若用它驱动完成,会把"另一个 claude 会话答完了"误判成本任务 agent 答完 → claude
            // 完成漏报(只剩 claude 自己 hook 弹的无声通知)。完成检测一律走 3s 轮询的
            // poll_agent_turn_from_transcript → read_for_cwd(按 task.cwd 精确定位 + 排除超限
            // 巨型会话)。codex 因会话按日期分目录、snapshot 自带精确 cwd,无此碰撞,保留其
            // watcher 完成路径。
            let _ = app_for_session.emit("claude_session_changed", &sess);
        }
    });

    // Agent watch v3: Codex session 监听
    let app_for_codex = app.clone();
    let (codex_tx, mut codex_rx) =
        tokio::sync::mpsc::unbounded_channel::<Option<vibeterm_agent_watch::CodexSnapshot>>();
    vibeterm_agent_watch::codex::session::spawn_watcher(codex_tx);
    tauri::async_runtime::spawn(async move {
        while let Some(snap) = codex_rx.recv().await {
            // watcher 只刷新显示(model/ctx)。完成检测**一律走 3s 轮询的
            // poll_agent_turn_for_terminal**(per-terminal:按每个 agent 终端各自 cwd 检测)——
            // watcher 推的是全局最新 rollout,不知对应哪个 task/terminal,无法 per-terminal 归属。
            let _ = app_for_codex.emit("codex_session_changed", &snap);
        }
    });

    // Agent watch v4: Antigravity (`agy`) session 监听
    let app_for_agy = app.clone();
    let (agy_tx, mut agy_rx) =
        tokio::sync::mpsc::unbounded_channel::<Option<vibeterm_agent_watch::AgySession>>();
    vibeterm_agent_watch::agy::spawn_watcher(agy_tx);
    tauri::async_runtime::spawn(async move {
        while let Some(sess) = agy_rx.recv().await {
            let _ = app_for_agy.emit("agy_session_changed", &sess);
        }
    });

    // Agent watch v5: xAI Grok (`grok`) session 监听
    let app_for_grok = app.clone();
    let (grok_tx, mut grok_rx) =
        tokio::sync::mpsc::unbounded_channel::<Option<vibeterm_agent_watch::GrokSession>>();
    vibeterm_agent_watch::grok::spawn_watcher(grok_tx);
    tauri::async_runtime::spawn(async move {
        while let Some(sess) = grok_rx.recv().await {
            let _ = app_for_grok.emit("grok_session_changed", &sess);
        }
    });

    // agent 进程识别轮询(每 3s)
    //   每轮拉一次全进程表(一次 ps),对每个 task 的 terminals 的 shell pid 做后代识别。
    //   有变化 emit tasks_changed。
    //   独立 std 线程而非 tokio task:轮询体是同步 I/O(spawn ps + 逐终端读 transcript,
    //   claude 单文件可到 64MB / codex 16MB 的解析),放 tokio worker 上会把 runtime 卡住。
    let app_for_agent = app.clone();
    let spawned = std::thread::Builder::new()
        .name("agent-poll".into())
        .spawn(move || loop {
            std::thread::sleep(std::time::Duration::from_secs(3));
            let state = match app_for_agent.try_state::<AppState>() {
                Some(s) => s,
                None => continue,
            };
            let pairs = match state.tasks.task_terminal_ids() {
                Ok(v) => v,
                Err(_) => continue,
            };
            if pairs.is_empty() {
                continue;
            }
            let procs = vibeterm_status::ProcessTable::snapshot();
            let mut any_changed = false;
            let mut turn_dirty = false;
            for (task_id, term_ids) in pairs {
                // **per-terminal**:一个 task 可分屏多个 agent,逐终端独立识别 + 独立完成检测,
                // 不再只认第一个 agent(否则后开的 agent 完成检测不到 → 不通知 + 答完误判黄圈)。
                // stall 也只对真跑 agent 的终端开(辅助 idle shell 不开,见下方)。
                let mut agent_per_term: Vec<(TerminalId, Option<String>, Option<u32>)> = Vec::new();
                for term_id in &term_ids {
                    let detected = state
                        .terminals
                        .pid_of(*term_id)
                        .and_then(|pid| procs.detect_agent_pid_for_shell(pid));
                    let kind = detected.map(|(k, _)| k.as_str().to_string());
                    let agent_pid = detected.map(|(_, pid)| pid);
                    agent_per_term.push((*term_id, kind.clone(), agent_pid));
                    // per-terminal 写入该终端的 agent kind。
                    if let Ok(true) = state.tasks.set_agent_kind(task_id, *term_id, kind) {
                        any_changed = true;
                    }
                }
                // 兜底完成检测:逐 agent 终端,用**该终端自己的 cwd**主动读 transcript 完成态。
                // (watcher 不可靠 + 不知 per-terminal 归属;这里 task_id + term_id + cwd 都精确。)
                for (term_id, kind, agent_pid) in &agent_per_term {
                    if let Some(kind) = kind {
                        if poll_agent_turn_for_terminal(
                            &app_for_agent,
                            &state,
                            task_id,
                            *term_id,
                            kind,
                            *agent_pid,
                        ) {
                            turn_dirty = true;
                        }
                    }
                }
                // 按 per-terminal 嗅探到的 agent kind:
                //   - 装对应授权框正则(set_agent_rules) → body 正则识别 WaitingInput;
                //   - 真跑 agent 的 terminal 才开 stall 检测(辅助 idle shell 不开)。
                // 与 200ms tick 同样:先在 map 锁内快照 (kind, Arc<detector>),释放外锁后再
                // 逐个取内锁 + 回写 registry,不在持 map 锁期间嵌套 detector 锁 / tasks 锁。
                let detectors: Vec<(
                    TerminalId,
                    Option<String>,
                    Arc<std::sync::Mutex<StatusDetector>>,
                )> = match state.status_detectors.lock() {
                    Ok(m) => agent_per_term
                        .iter()
                        .filter_map(|(tid, kind, _)| {
                            m.get(tid).map(|d| (*tid, kind.clone(), d.clone()))
                        })
                        .collect(),
                    Err(_) => continue,
                };
                for (term_id, kind, d) in detectors {
                    let flipped = if let Ok(mut det) = d.lock() {
                        let before_epoch = det.epoch();
                        det.set_agent_rules(kind.as_deref());
                        let stall_flip = if kind.is_some() {
                            det.enable_stall_detection(0);
                            None
                        } else {
                            // agent 退出回 shell:Stalled→Idle 的返回值要回写
                            // registry,否则红橙描边环挂到下一个 PTY chunk 才消。
                            det.disable_stall_detection()
                        };
                        let after_epoch = det.epoch();
                        if let Some(s) = stall_flip {
                            Some((s, after_epoch))
                        } else if after_epoch != before_epoch {
                            Some((det.current(), after_epoch))
                        } else {
                            None
                        }
                    } else {
                        None
                    };
                    if let Some((s, epoch)) = flipped {
                        if let Ok(Some((tid, prev_agg, new_agg))) = state
                            .tasks
                            .update_terminal_status_with_epoch(term_id, s, false, epoch)
                        {
                            any_changed = true;
                            if new_agg == vibeterm_ipc::TaskStatus::WaitingInput
                                && prev_agg != vibeterm_ipc::TaskStatus::WaitingInput
                            {
                                crate::notify::fire_waiting_input_notification(
                                    &app_for_agent,
                                    &state.tasks,
                                    tid,
                                );
                            }
                        }
                    }
                }
            }
            if any_changed || turn_dirty {
                emit_tasks_changed_coalesced(&app_for_agent);
                if turn_dirty {
                    refresh_dock_badge(&app_for_agent, &state.tasks);
                }
            }
        });
    if let Err(e) = spawned {
        tracing::error!(err = %e, "agent-poll 线程启动失败:agent 识别 / 完成检测不可用");
    }

    // last_output 节流轮询(750ms/轮)
    //   每个 task 取 terminal_ids.last() 的末行,与上轮快照比较,
    //   有差异才 emit_tasks_changed。避免 stdout 频繁刷新时 emit 风暴。
    let app_for_tail = app.clone();
    tauri::async_runtime::spawn(async move {
        let interval = std::time::Duration::from_millis(750);
        let mut prev: std::collections::HashMap<vibeterm_ipc::TaskId, Option<String>> =
            std::collections::HashMap::new();
        loop {
            tokio::time::sleep(interval).await;
            let state = match app_for_tail.try_state::<AppState>() {
                Some(s) => s,
                None => continue,
            };
            let pairs = match state.tasks.task_terminal_ids() {
                Ok(v) => v,
                Err(_) => continue,
            };
            let mut any_changed = false;
            let mut alive: std::collections::HashSet<vibeterm_ipc::TaskId> =
                std::collections::HashSet::new();
            for (task_id, term_ids) in pairs {
                alive.insert(task_id);
                let tail = if term_ids.is_empty() {
                    None
                } else {
                    state.terminals.most_recent_tail(&term_ids)
                };
                let prev_tail = prev.get(&task_id).cloned().unwrap_or(None);
                if prev_tail != tail {
                    prev.insert(task_id, tail);
                    any_changed = true;
                }
            }
            // 清理已删任务的快照
            prev.retain(|k, _| alive.contains(k));
            if any_changed {
                emit_tasks_changed_coalesced(&app_for_tail);
            }
        }
    });

    // worktree 状态轮询(活跃任务 5s/轮,静默任务 60s/轮,最多 4 路并发)
    //   避免 50~100 个静默 worktree 每 5s 串行拉起 100 次 `git status` 子进程风暴。
    let app_for_poll = app.clone();
    tauri::async_runtime::spawn(async move {
        let interval = std::time::Duration::from_secs(5);
        let idle_refresh = std::time::Duration::from_secs(60);
        let mut last_polled: std::collections::HashMap<vibeterm_ipc::TaskId, std::time::Instant> =
            std::collections::HashMap::new();
        loop {
            tokio::time::sleep(interval).await;
            let state = match app_for_poll.try_state::<AppState>() {
                Some(s) => s,
                None => continue,
            };
            let pairs = match state.tasks.worktree_tasks() {
                Ok(v) => v,
                Err(_) => continue,
            };
            if pairs.is_empty() {
                last_polled.clear();
                continue;
            }
            let alive_ids: std::collections::HashSet<vibeterm_ipc::TaskId> =
                pairs.iter().map(|(id, _)| *id).collect();
            last_polled.retain(|id, _| alive_ids.contains(id));

            let active_main = state.tasks.active_main();
            let term_map: std::collections::HashMap<vibeterm_ipc::TaskId, Vec<TerminalId>> = state
                .tasks
                .task_terminal_ids()
                .unwrap_or_default()
                .into_iter()
                .collect();

            let mut due: Vec<(vibeterm_ipc::TaskId, vibeterm_ipc::WorktreeRef)> = Vec::new();
            for (task_id, wt) in pairs {
                let is_active = active_main == Some(task_id);
                let has_recent_pty = term_map
                    .get(&task_id)
                    .map(|tids| {
                        tids.iter().any(|tid| {
                            state
                                .status_detectors
                                .lock()
                                .ok()
                                .and_then(|m| m.get(tid).cloned())
                                .and_then(|d| {
                                    d.lock().ok().map(|g| g.since_last_chunk_ms() <= 15_000)
                                })
                                .unwrap_or(false)
                        })
                    })
                    .unwrap_or(false);
                let stale = match last_polled.get(&task_id) {
                    None => true,
                    Some(t) => t.elapsed() >= idle_refresh,
                };
                if is_active || has_recent_pty || stale {
                    last_polled.insert(task_id, std::time::Instant::now());
                    due.push((task_id, wt));
                }
            }
            if due.is_empty() {
                continue;
            }

            let mut any_changed = false;
            for chunk in due.chunks(4) {
                let mut set = tokio::task::JoinSet::new();
                for (task_id, wt) in chunk.iter().cloned() {
                    set.spawn(async move {
                        let raw_wt = wt.worktree_path.clone();
                        let wt_path =
                            tokio::task::spawn_blocking(move || validated_worktree_path(&raw_wt))
                                .await
                                .ok()
                                .flatten()?;
                        let st = vibeterm_git::worktree_status(&wt_path).await.ok()?;
                        Some((task_id, wt, st))
                    });
                }
                while let Some(res) = set.join_next().await {
                    let Some((task_id, _wt, st)) = res.ok().flatten() else {
                        continue;
                    };
                    if state
                        .tasks
                        .update_worktree_status_with_files(
                            task_id,
                            st.head,
                            st.branch,
                            st.is_dirty,
                            st.ahead,
                            st.behind,
                            st.changed_files,
                            now_ms(),
                        )
                        .unwrap_or(false)
                    {
                        any_changed = true;
                    }
                }
            }
            if any_changed {
                emit_tasks_changed_coalesced(&app_for_poll);
            }
        }
    });

    // 全局 status-tick 任务(200ms/轮):遍历所有活跃 StatusDetector 做 stall/idle
    // 时间态判定. 取代旧的"每终端一个 OS 线程"——单任务即可; detector 一旦从
    // status_detectors 摘除(close / PTY 退出)就自动不再被 tick,无线程泄漏可能.
    let app_for_status_tick = app.clone();
    tauri::async_runtime::spawn(async move {
        let interval = std::time::Duration::from_millis(200);
        loop {
            tokio::time::sleep(interval).await;
            let state = match app_for_status_tick.try_state::<AppState>() {
                Some(s) => s,
                None => continue,
            };
            // 快照 (tid, detector) 后立即释放 map 锁,避免 tick/emit 期间持锁.
            let detectors: Vec<(TerminalId, Arc<std::sync::Mutex<StatusDetector>>)> =
                match state.status_detectors.lock() {
                    Ok(m) => m.iter().map(|(k, v)| (*k, v.clone())).collect(),
                    Err(_) => continue,
                };
            let mut any_tick_changed = false;
            for (tid, det) in detectors {
                let (new_state, idle_by_osc, epoch) = {
                    let mut d = det.lock().unwrap_or_else(|p| p.into_inner());
                    (d.tick(), d.idle_by_osc(), d.epoch())
                };
                let Some(s) = new_state else { continue };
                // 单调 epoch 门控:若 PTY 读线程在释放锁后已推进到更大 epoch,
                // update_terminal_status_with_epoch 直接丢弃陈旧回写。
                if let Ok(Some((task_id, prev_agg, new_agg))) = state
                    .tasks
                    .update_terminal_status_with_epoch(tid, s, idle_by_osc, epoch)
                {
                    any_tick_changed = true;
                    let _ = app_for_status_tick.emit(
                        "task_status_changed",
                        serde_json::json!({"task_id": task_id, "status": s}),
                    );
                    let app_n = app_for_status_tick.clone();
                    let tasks_n = state.tasks.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        notify_status_transition(
                            &app_n,
                            &tasks_n,
                            task_id,
                            tid,
                            prev_agg,
                            new_agg,
                            idle_by_osc,
                        );
                        refresh_dock_badge(&app_n, &tasks_n);
                    })
                    .await;
                }
            }
            if any_tick_changed {
                emit_tasks_changed_coalesced(&app_for_status_tick);
            }
            // 每轮 tick 末尾:仅在存在未看完成或活跃计时器时才进 blocking 池检查持续提醒,
            // 避免每 200ms 阻塞 tokio worker 线程。
            let need_remind_check = state.tasks.unseen_done_count() > 0
                || state
                    .last_persistent_remind
                    .lock()
                    .map(|g| g.is_some())
                    .unwrap_or(false);
            if need_remind_check {
                let app_r = app_for_status_tick.clone();
                let _ = tokio::task::spawn_blocking(move || {
                    if let Some(st) = app_r.try_state::<AppState>() {
                        maybe_persistent_remind(&app_r, &st);
                    }
                })
                .await;
            }
        }
    });
}
