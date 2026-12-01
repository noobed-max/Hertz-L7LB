#!/usr/bin/env bash
# Concurrent-connection benchmark on one machine: hold COUNT client connections open through the
# io_uring engine, each sending a request every INTERVAL seconds, and record success counts and
# the load balancer's memory. Loopback source addresses 127.0.0.1-127.0.0.N give ~28k ephemeral
# ports each, so N=5 covers 110k connections.
#
#   COUNT=110000 ./benchmarking/local/bench_connections.sh
#
# Requires a release build: cargo build --release --bins (in Hertz-L7LB/).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BIN="${CARGO_TARGET_DIR:-$ROOT/Hertz-L7LB/target}/release"
COUNT="${COUNT:-110000}"
SOURCES="${SOURCES:-127.0.0.1,127.0.0.2,127.0.0.3,127.0.0.4,127.0.0.5}"
RAMP="${RAMP:-10000}"
HOLD="${HOLD:-60}"
INTERVAL="${INTERVAL:-20}"
LB_WORKERS="${LB_WORKERS:-2}"
LB_MEM="${LB_MEM:-3G}"
LG_MEM="${LG_MEM:-3G}"
LB_PORT=39400
BACKEND_PORT=39401
OUT="$ROOT/benchmarking/results/connections-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$OUT"

cleanup() { kill "${PIDS[@]}" 2>/dev/null || true; wait 2>/dev/null || true; }
PIDS=()
trap cleanup EXIT

{
  echo "date: $(date -Is)"
  echo "kernel: $(uname -r)"
  echo "cpu: $(lscpu | sed -n 's/^Model name: *//p')"
  echo "count=$COUNT sources=$SOURCES ramp=${RAMP}/s hold=${HOLD}s interval=${INTERVAL}s lb_workers=$LB_WORKERS"
  echo "memory caps: lb=$LB_MEM loadgen=$LG_MEM"
} >"$OUT/environment.txt"

taskset -c 4,10 "$BIN/hertz-backend" --listen "127.0.0.1:$BACKEND_PORT" --threads 2 --id bench >/dev/null &
PIDS+=($!)

cat >"$OUT/hertz.toml" <<EOF
[server]
listen_addr = "127.0.0.1:$LB_PORT"
workers = $LB_WORKERS
engine = "io_uring"
idle_timeout_ms = 600000
[[routes]]
name = "default"
path_prefix = "/"
[[routes.backends]]
addr = "127.0.0.1:$BACKEND_PORT"
[health_check]
interval_secs = 30
[telemetry]
prometheus_enabled = false
EOF

RUST_LOG=warn systemd-run --user --scope -p MemoryMax="$LB_MEM" -p MemorySwapMax=0 --quiet \
  "$BIN/hertz-l7lb" "$OUT/hertz.toml" >"$OUT/hertz.log" 2>&1 &
PIDS+=($!)
for _ in $(seq 100); do (exec 3<>"/dev/tcp/127.0.0.1/$LB_PORT") 2>/dev/null && break; sleep 0.1; done
LB_PID="$(pgrep -n -f "hertz-l7lb $OUT/hertz.toml")"
echo "lb pid $LB_PID; idle rss $(awk '/VmRSS/{print $2/1024 " MiB"}' "/proc/$LB_PID/status")" | tee -a "$OUT/environment.txt"

systemd-run --user --scope -p MemoryMax="$LG_MEM" -p MemorySwapMax=0 --quiet \
  taskset -c 2,3,8,9 "$BIN/hertz-loadgen" connections --target "127.0.0.1:$LB_PORT" --count "$COUNT" \
  --source-ips "$SOURCES" --ramp "$RAMP" --hold "$HOLD" --interval "$INTERVAL" --lb-pid "$LB_PID" --threads 4 \
  2> >(tee "$OUT/progress.log" | awk 'NR % 5 == 0' >&2) | tee "$OUT/connections.json"

{
  echo "established sockets at end (ss -s):"
  ss -s | head -3
} >>"$OUT/environment.txt"
echo "results: $OUT"
