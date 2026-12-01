#!/usr/bin/env bash
# Latency benchmark on one machine (loopback): direct-to-backend baseline, io_uring engine and
# epoll engine, at several fixed request rates. Every process is pinned to its own cores.
#
#   ./benchmarking/local/bench_latency.sh [rates...]        (default: 5000 10000 20000 40000)
#
# Requires a release build: cargo build --release --bins (in Hertz-L7LB/).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BIN="${CARGO_TARGET_DIR:-$ROOT/Hertz-L7LB/target}/release"
RATES=("${@:-5000 10000 20000 40000}")
read -r -a RATES <<<"${RATES[*]}"
DURATION="${DURATION:-20}"
WARMUP="${WARMUP:-3}"
CONNS="${CONNS:-64}"
# Defaults suit a 6-core/12-thread CPU where logical CPUs i and i+6 share a physical core:
# LB workers on physical cores 0-1 (siblings left idle), loadgen on cores 2-3, backend on core 4.
LB_WORKERS="${LB_WORKERS:-2}"
LG_CPUS="${LG_CPUS:-2,3,8,9}"
BE_CPUS="${BE_CPUS:-4,10}"
LB_PORT=39300
BACKEND_PORT=39301
OUT="$ROOT/benchmarking/results/latency-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"

cleanup() { kill "${PIDS[@]}" 2>/dev/null || true; wait 2>/dev/null || true; }
PIDS=()
trap cleanup EXIT

{
  echo "date: $(date -Is)"
  echo "kernel: $(uname -r)"
  echo "cpu: $(lscpu | sed -n 's/^Model name: *//p')"
  echo "pinning: lb workers=${LB_WORKERS} on cpus 0..$((LB_WORKERS-1)), loadgen cpus ${LG_CPUS}, backend cpus ${BE_CPUS}"
  echo "duration=${DURATION}s warmup=${WARMUP}s connections=${CONNS}"
} >"$OUT/environment.txt"

taskset -c "$BE_CPUS" "$BIN/hertz-backend" --listen "127.0.0.1:$BACKEND_PORT" --threads 2 --id bench >/dev/null &
PIDS+=($!)

lb_config() {
  cat <<EOF
[server]
listen_addr = "127.0.0.1:$LB_PORT"
workers = $LB_WORKERS
engine = "$1"
[[routes]]
name = "default"
path_prefix = "/"
strategy = "round_robin"
[[routes.backends]]
addr = "127.0.0.1:$BACKEND_PORT"
[health_check]
interval_secs = 30
path = "/health"
[rate_limit]
strategy = "none"
[telemetry]
prometheus_enabled = false
EOF
}

wait_port() { for _ in $(seq 100); do (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null && return 0; sleep 0.1; done; return 1; }

run_rates() {  # label target-port
  for rate in "${RATES[@]}"; do
    taskset -c "$LG_CPUS" "$BIN/hertz-loadgen" latency --target "127.0.0.1:$2" --rate "$rate" \
      --connections "$CONNS" --duration "$DURATION" --warmup "$WARMUP" --threads 4 \
      | sed "s/^{/{\"setup\":\"$1\",/" | tee -a "$OUT/latency.jsonl"
  done
}

wait_port "$BACKEND_PORT"
run_rates direct "$BACKEND_PORT"

for engine in io_uring epoll; do
  lb_config "$engine" >"$OUT/hertz-$engine.toml"
  RUST_LOG=warn "$BIN/hertz-l7lb" "$OUT/hertz-$engine.toml" >"$OUT/hertz-$engine.log" 2>&1 &
  LB_PID=$!
  wait_port "$LB_PORT"
  run_rates "hertz-$engine" "$LB_PORT"
  kill "$LB_PID"; wait "$LB_PID" 2>/dev/null || true
done

echo "results: $OUT/latency.jsonl"
