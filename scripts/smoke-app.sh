#!/usr/bin/env bash
# .app launch smoke loop(M14-A)
#
# 用法:scripts/smoke-app.sh [--build] [--duration N]
#   --build      :跑前先 `pnpm tauri build --bundles app`(默认跳过,用现有 bundle)
#   --duration N :app 运行 N 秒后采集证据并 kill(默认 8 秒)
#
# 验证 4 个东西:
#   1. .app launch 不立刻崩(进程 N 秒后仍存活)
#   2. stdout/stderr 没有 panic / abort / FATAL / segfault
#   3. Rust tracing 出现 "pty spawned"(证明 PTY 真起)
#   4. screencapture 截一张图存到 .smoke/(便于人工 / CI artifact 检查)
#
# Exit 0:全 4 项通过
# Exit 非 0:打印失败项

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
APP_PATH="$REPO_ROOT/src-tauri/target/release/bundle/macos/VibeTerm.app"
BINARY="$APP_PATH/Contents/MacOS/vibeterm"
SMOKE_DIR="$REPO_ROOT/.smoke"
mkdir -p "$SMOKE_DIR"

DURATION=8
DO_BUILD=0
while [[ $# -gt 0 ]]; do
  case "$1" in
    --build) DO_BUILD=1 ;;
    --duration) DURATION="$2"; shift ;;
    *) echo "unknown arg: $1" >&2; exit 2 ;;
  esac
  shift
done

if [[ "$DO_BUILD" == "1" ]]; then
  echo "==> rebuild bundle"
  (cd "$REPO_ROOT" && APPLE_SIGNING_IDENTITY="${APPLE_SIGNING_IDENTITY:-}" pnpm tauri build --bundles app)
fi

if [[ ! -x "$BINARY" ]]; then
  echo "FAIL: binary not found at $BINARY (run with --build first)" >&2
  exit 1
fi

# 安全门:release 构建无条件忽略 VIBETERM_CONFIG_DIR(见 vibeterm-config::config_dir 的
# debug_assertions 门),smoke 实例会直接读写真实 ~/Library/Application Support/VibeTerm。
# 1) 检测到其他正在运行的 vibeterm 实例 → 拒绝执行(防 last-writer-wins 抢配置)。
#    用变量 + awk 避免 `set -o pipefail` 下管道接 `grep -q` 触发 SIGPIPE。
# 2) 本地已存在真实配置目录且未显式传入 ALLOW_REAL_CONFIG=1(CI runner 上无此目录)→
#    拒绝执行,避免把用户真实配置改坏。
RUNNING_PROCS="$(ps -axo command= || true)"
if awk -v bin="$BINARY" 'index($0, "Contents/MacOS/vibeterm") && !index($0, bin) { found=1 } END { exit !found }' <<< "$RUNNING_PROCS"; then
  echo "FAIL: 检测到用户正在运行的 VibeTerm 实例;release smoke 无法隔离 config,拒绝启动以免覆盖真实配置" >&2
  exit 3
fi
REAL_CONFIG_DIR="$HOME/Library/Application Support/VibeTerm"
if [[ -d "$REAL_CONFIG_DIR" && "${ALLOW_REAL_CONFIG:-0}" != "1" && -z "${CI:-}" ]]; then
  echo "FAIL: 检测到真实用户配置目录 $REAL_CONFIG_DIR;release 构建会忽略 VIBETERM_CONFIG_DIR。如确认继续请设 ALLOW_REAL_CONFIG=1" >&2
  exit 3
fi

# 清理之前可能残留的同一路径 smoke 进程(精确匹配二进制路径,不误伤其他进程)
STALE_PIDS="$(ps -axo pid=,command= | awk -v bin="$BINARY" '{ pid=$1; sub(/^[[:space:]]*[0-9]+[[:space:]]+/, ""); if ($0 == bin) print pid }' || true)"
if [[ -n "$STALE_PIDS" ]]; then
  while IFS= read -r stale_pid; do
    [[ -n "$stale_pid" ]] && kill "$stale_pid" 2>/dev/null || true
  done <<< "$STALE_PIDS"
  sleep 1
fi

TS=$(date +%Y%m%d-%H%M%S)
STDOUT_LOG="$SMOKE_DIR/$TS-stdout.log"
SCREENSHOT="$SMOKE_DIR/$TS-screen.png"

APP_PID=""
cleanup() {
  if [[ -n "${APP_PID:-}" ]]; then
    kill "$APP_PID" 2>/dev/null || true
    wait "$APP_PID" 2>/dev/null || true
    APP_PID=""
  fi
}
trap cleanup EXIT INT TERM

echo "==> note: release bundle uses standard Application Support dir (VIBETERM_CONFIG_DIR is debug-only)"

echo "==> launching binary directly to capture Rust tracing"
# 必须设 RUST_LOG, 否则 release 二进制默认不输出 tracing → 下面"无 panic"
# 与"pty spawned"两项日志扫描会变成空判(恒过/恒挂). 尊重外部已设的 RUST_LOG.
RUST_LOG="${RUST_LOG:-info}" "$BINARY" > "$STDOUT_LOG" 2>&1 &
APP_PID=$!

# 等启动稳定
echo "==> waiting $DURATION seconds for app to settle"
sleep "$DURATION"

# 验证 1:进程仍存活
if ! kill -0 "$APP_PID" 2>/dev/null; then
  echo "FAIL: process died within $DURATION seconds"
  echo "--- stdout/stderr ---"
  cat "$STDOUT_LOG"
  APP_PID=""
  exit 1
fi
echo "PASS: process alive after ${DURATION}s (pid=$APP_PID)"

# 验证 4:截图(在 kill 之前,让窗口还在)
if /usr/sbin/screencapture -x -o "$SCREENSHOT" 2>/dev/null; then
  echo "PASS: screenshot saved → $SCREENSHOT"
else
  echo "WARN: screencapture failed(possibly no display permission;not fatal)"
fi

# kill app
cleanup

# 验证 2:stdout/stderr 中无 panic / abort / FATAL / segfault
# (macOS `log show` 在某些机器上极慢;Rust panic 一定会写 stderr,
#  改用 stdout log 扫描更快更可靠)
echo "==> scanning captured stderr for panic/abort/segfault"
if grep -iE "panicked at|fatal error|segmentation fault|RUST_BACKTRACE|abort\(\)" "$STDOUT_LOG" > /dev/null; then
  echo "FAIL: panic/abort detected in stderr:"
  grep -iE "panicked at|fatal error|segmentation fault|RUST_BACKTRACE|abort\(\)" "$STDOUT_LOG" | head -5
  exit 1
fi
echo "PASS: no panic/abort in stderr"

# 验证 3:Rust tracing 出现 'pty spawned'
# (说明 PTY 真 spawn 成功,IPC handler 真跑了)
if grep -q "pty spawned" "$STDOUT_LOG"; then
  echo "PASS: 'pty spawned' tracing seen"
else
  echo "FAIL: no 'pty spawned' tracing in stdout — IPC handler may not be triggered"
  echo "--- stdout tail ---"
  tail -20 "$STDOUT_LOG"
  exit 1
fi

echo
echo "==> SMOKE PASSED"
echo "    log:        $STDOUT_LOG"
echo "    screenshot: $SCREENSHOT"
