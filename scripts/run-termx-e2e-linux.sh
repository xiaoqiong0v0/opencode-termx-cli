#!/usr/bin/env bash
# termx-service Linux e2e 入口（WSL/Linux）：按需构建 service/relay → 逐套件启动独立
# service → 跑 node e2e → 只停本入口启动的 service。
#
# 用法：
#   bash scripts/run-termx-e2e-linux.sh [--suite payload|read-last|incomplete|writer-probe|start-process|all]
#     [--port <n>] [--target-dir <dir>] [--runtime-source <dir>]
#     [--cargo-target-dir <dir>] [--skip-build]
# 环境变量：TERMX_E2E_SKIP_BUILD=1 / TERMX_E2E_PORT / TERMX_E2E_TARGET_DIR /
#   TERMX_E2E_RUNTIME_SOURCE / TERMX_E2E_CARGO_TARGET_DIR / TERMX_E2E_BASE
# 默认：--suite all 跑 payload/read-last/incomplete/writer-probe/start-process；port=0（由系统分配并写入
#   <config>/port）；cargo target 在 WSL 原生目录 ~/.cache/termx-target-linux，构建后把
#   termx-service/termx-relay 复制到 <target-dir>/debug/（默认 .tmp/target-linux/debug/）；
#   每套件独立 config/log 在 .tmp/scratch/termx-e2e-linux/run-<pid>/<suite>/（避免并发/碰 Windows e2e 产物）。
# runtime catalog 缺省 .tmp/termx-pwsh-linux-int（含 index.json + termx-pwsh/，platform=linux）：
#   必须来自 Linux publish（host 含 Start-Process 矩阵改写），不能混入 Windows 交叉构建的
#   Microsoft.PowerShell.Commands.Management.dll（否则 Start-Process 报 LoadUserProfile/平台不支持）。
# 不修改共享 .tmp/termx-e2e-runtime，不 kill 非本入口启动的 service。
set -u

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

# WSL 常见工具链路径：调用方未设置时补上（不覆盖已有 PATH）。
if [ -d "$HOME/.cargo/bin" ]; then
  case ":$PATH:" in *":$HOME/.cargo/bin:"*) ;; *) PATH="$HOME/.cargo/bin:$PATH" ;; esac
fi
if [ -d "$HOME/.volta/bin" ]; then
  case ":$PATH:" in *":$HOME/.volta/bin:"*) ;; *) PATH="$HOME/.volta/bin:$PATH" ;; esac
fi
export PATH

SUITE="all"
PORT="${TERMX_E2E_PORT:-0}"
TARGET_DIR="${TERMX_E2E_TARGET_DIR:-$ROOT/.tmp/target-linux}"
RUNTIME_SOURCE="${TERMX_E2E_RUNTIME_SOURCE:-$ROOT/.tmp/termx-pwsh-linux-int}"
CARGO_TARGET_DIR="${TERMX_E2E_CARGO_TARGET_DIR:-$HOME/.cache/termx-target-linux}"
SKIP_BUILD="${TERMX_E2E_SKIP_BUILD:-0}"
E2E_BASE="${TERMX_E2E_BASE:-$ROOT/.tmp/scratch/termx-e2e-linux/run-$$}"

usage() {
  cat <<'EOF'
用法: bash scripts/run-termx-e2e-linux.sh [选项]
  --suite <payload|read-last|incomplete|writer-probe|start-process|all>  套件（缺省 all）
  --port <n>                  service 端口（缺省 0，由系统分配并写 port 文件）
  --target-dir <dir>          service/relay 二进制目录（缺省 .tmp/target-linux）
  --runtime-source <dir>      runtime catalog 目录（缺省 .tmp/termx-pwsh-linux-int）
  --cargo-target-dir <dir>    WSL 原生 cargo target（缺省 ~/.cache/termx-target-linux）
  --skip-build                复用已有二进制（不跑 cargo build）
  -h, --help                  打印本帮助
环境变量：TERMX_E2E_SKIP_BUILD / TERMX_E2E_PORT / TERMX_E2E_TARGET_DIR /
  TERMX_E2E_RUNTIME_SOURCE / TERMX_E2E_CARGO_TARGET_DIR / TERMX_E2E_BASE
说明：--runtime-source 需来自 Linux publish 且含 Start-Process 矩阵改写（不能混入 Windows 交叉
  构建的 Microsoft.PowerShell.Commands.Management.dll，否则 Start-Process 报 LoadUserProfile/
  平台不支持）；--suite all 现已包含 start-process。
EOF
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --suite|-Suite)
      [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }
      SUITE="$2"
      shift 2
      ;;
    --suite=*) SUITE="${1#*=}"; shift ;;
    --port|-Port)
      [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }
      PORT="$2"
      shift 2
      ;;
    --port=*) PORT="${1#*=}"; shift ;;
    --target-dir|-TargetDir)
      [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }
      TARGET_DIR="$2"
      shift 2
      ;;
    --target-dir=*) TARGET_DIR="${1#*=}"; shift ;;
    --runtime-source|-RuntimeSource)
      [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }
      RUNTIME_SOURCE="$2"
      shift 2
      ;;
    --runtime-source=*) RUNTIME_SOURCE="${1#*=}"; shift ;;
    --cargo-target-dir)
      [ "$#" -ge 2 ] || { echo "missing value for $1" >&2; exit 2; }
      CARGO_TARGET_DIR="$2"
      shift 2
      ;;
    --cargo-target-dir=*) CARGO_TARGET_DIR="${1#*=}"; shift ;;
    --skip-build|-SkipBuild) SKIP_BUILD=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *)
      echo "unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "$SUITE" in
  all) SUITES=(payload read-last incomplete writer-probe start-process) ;;
  payload|read-last|incomplete|writer-probe|start-process) SUITES=("$SUITE") ;;
  *)
    echo "invalid suite: $SUITE" >&2
    exit 2
    ;;
esac

suite_script() {
  case "$1" in
    payload) echo "payload-e2e.mjs" ;;
    read-last) echo "read-last-e2e.mjs" ;;
    incomplete) echo "incomplete-e2e.mjs" ;;
    writer-probe) echo "linux-writer-probe-e2e.mjs" ;;
    start-process) echo "start-process-e2e.mjs" ;;
  esac
}

if [ ! -f "$RUNTIME_SOURCE/index.json" ]; then
  echo "missing runtime catalog: $RUNTIME_SOURCE（需来自 Linux publish 且含 index.json 与 termx-pwsh/，不能混入 Windows 交叉构建的 Microsoft.PowerShell.Commands.Management.dll，否则 Start-Process 报 LoadUserProfile/平台不支持；可用 --runtime-source 覆盖）" >&2
  exit 1
fi
RUNTIME_SOURCE="$(cd "$RUNTIME_SOURCE" && pwd)"

mkdir -p "$TARGET_DIR/debug"
TARGET_DIR="$(cd "$TARGET_DIR" && pwd)"
svc_path="$TARGET_DIR/debug/termx-service"
relay_path="$TARGET_DIR/debug/termx-relay"
plugin_dist="$ROOT/opencode-plugin/termx/dist/cli.js"

if [ "$SKIP_BUILD" != "1" ]; then
  echo "==> cargo build -p termx-service -p termx-relay (CARGO_TARGET_DIR=$CARGO_TARGET_DIR)"
  if ! (cd "$ROOT" && CARGO_TARGET_DIR="$CARGO_TARGET_DIR" cargo build -p termx-service -p termx-relay); then
    echo "cargo build failed" >&2
    exit 1
  fi
  cp -f "$CARGO_TARGET_DIR/debug/termx-service" "$svc_path" || exit 1
  cp -f "$CARGO_TARGET_DIR/debug/termx-relay" "$relay_path" || exit 1
  chmod +x "$svc_path" "$relay_path" 2>/dev/null || true
fi

if [ ! -x "$svc_path" ]; then
  echo "missing test service: $svc_path（去掉 --skip-build 或先构建）" >&2
  exit 1
fi
if [ ! -x "$relay_path" ]; then
  echo "missing test relay: $relay_path（去掉 --skip-build 或先构建）" >&2
  exit 1
fi
if [ ! -f "$plugin_dist" ]; then
  echo "missing plugin dist: $plugin_dist（先在 opencode-plugin/termx 下 npm run build）" >&2
  exit 1
fi
if ! command -v node >/dev/null 2>&1; then
  echo "node not found in PATH" >&2
  exit 1
fi

current_pid=""
cleanup() {
  if [ -n "$current_pid" ] && kill -0 "$current_pid" 2>/dev/null; then
    kill -TERM "$current_pid" 2>/dev/null || true
    for _ in $(seq 1 50); do
      kill -0 "$current_pid" 2>/dev/null || break
      sleep 0.1
    done
    if kill -0 "$current_pid" 2>/dev/null; then
      kill -KILL "$current_pid" 2>/dev/null || true
    fi
  fi
  current_pid=""
}
trap cleanup EXIT
trap 'cleanup; exit 130' INT TERM

wait_service_ready() {
  local config_dir="$1"
  local log_dir="$2"
  local pid="$3"
  local deadline
  deadline=$(( $(date +%s) + 20 ))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    if ! kill -0 "$pid" 2>/dev/null; then
      echo "termx-service exited before ready（见 $log_dir/service.stdout.log）" >&2
      return 1
    fi
    if [ -s "$config_dir/port" ] && [ -s "$config_dir/token" ]; then
      return 0
    fi
    sleep 0.1
  done
  echo "termx-service did not become ready within 20s（见 $log_dir）" >&2
  return 1
}

failed=()
for s in "${SUITES[@]}"; do
  echo "==> suite: $s"
  suite_dir="$E2E_BASE/$s"
  config_dir="$suite_dir/config"
  log_dir="$suite_dir/logs"
  rm -rf "$suite_dir"
  mkdir -p "$config_dir" "$log_dir"
  if ! ln -sfn "$RUNTIME_SOURCE" "$config_dir/runtimes"; then
    echo "[$s] failed to link runtimes: $RUNTIME_SOURCE -> $config_dir/runtimes" >&2
    failed+=("$s")
    continue
  fi

  "$svc_path" --config-dir "$config_dir" --port "$PORT" --log-dir "$log_dir" \
    --log-enabled true --log-max-days 1 >"$log_dir/service.stdout.log" 2>&1 &
  current_pid=$!
  echo "[$s] started pid=$current_pid"
  code=1
  if wait_service_ready "$config_dir" "$log_dir" "$current_pid"; then
    script_name="$(suite_script "$s")"
    node "$ROOT/scripts/e2e/$script_name" "$config_dir" 2>&1 | tee "$log_dir/e2e.log"
    code=${PIPESTATUS[0]}
  fi
  cleanup
  echo "[$s] stopped service; exit=$code"
  if [ "$code" -ne 0 ] && [ "$s" = "start-process" ]; then
    echo "[$s] hint: runtime catalog 需来自 Linux publish（不能混入 Windows 交叉构建的 Microsoft.PowerShell.Commands.Management.dll，否则 Start-Process 报 LoadUserProfile/平台不支持）" >&2
  fi
  if [ "$code" -ne 0 ]; then
    failed+=("$s")
  fi
done

if [ "${#failed[@]}" -gt 0 ]; then
  echo "FAILED suites: ${failed[*]}（共 ${#failed[@]} 个）"
  exit 1
fi
echo "ALL SUITES OK"
exit 0
