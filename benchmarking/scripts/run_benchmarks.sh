#!/usr/bin/env bash
# =============================================================================
# run_benchmarks.sh — Full benchmark suite: Hertz-L7LB vs Pingora vs BFE
#
# Usage:
#   ./scripts/run_benchmarks.sh              # Run all benchmarks
#   ./scripts/run_benchmarks.sh hertz        # Only Hertz
#   ./scripts/run_benchmarks.sh pingora      # Only Pingora
#   ./scripts/run_benchmarks.sh bfe          # Only BFE
#
# Prerequisites:
#   1. Run ./scripts/install_tools.sh
#   2. Run ./scripts/build_all.sh
# =============================================================================
set -uo pipefail  # No set -e: we handle errors per-section

# ─── Raise file descriptor limit ─────────────────────────────────────
# Connection pooling + high concurrency benchmarks need many FDs.
# Default 1024 is far too low for 1000+ concurrent connections.
ulimit -n 65536 2>/dev/null || ulimit -n 16384 2>/dev/null || \
    echo "Warning: Could not raise FD limit. Run: ulimit -n 65536"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BENCH_DIR="$(dirname "$SCRIPT_DIR")"
PROJECT_DIR="$(dirname "$BENCH_DIR")"
RESULTS_DIR="$BENCH_DIR/results"
TIMESTAMP=$(date +"%Y%m%d_%H%M%S")
RESULTS_RUN_DIR="$RESULTS_DIR/$TIMESTAMP"

# Benchmark parameters
DURATION="30s"
THREADS=4
CONNECTIONS=100
HIGH_CONNECTIONS=1000
WARM_UP=5

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
CYAN='\033[0;36m'
NC='\033[0m'
BOLD='\033[1m'

log() { echo -e "${CYAN}[$(date +'%H:%M:%S')]${NC} $*"; }
success() { echo -e "${GREEN}✓${NC} $*"; }
warn() { echo -e "${YELLOW}⚠${NC} $*"; }
error() { echo -e "${RED}✗${NC} $*"; }
header() {
    echo ""
    echo -e "${BOLD}${BLUE}═══════════════════════════════════════════════════════${NC}"
    echo -e "${BOLD}${BLUE}  $*${NC}"
    echo -e "${BOLD}${BLUE}═══════════════════════════════════════════════════════${NC}"
}

# ─── Utility ──────────────────────────────────────────────────────────
wait_for_port() {
    local port=$1 name=$2 max_wait=30 waited=0
    while ! nc -z 127.0.0.1 "$port" 2>/dev/null; do
        sleep 0.5
        waited=$((waited + 1))
        if [ $waited -ge $((max_wait * 2)) ]; then
            error "$name did not start on port $port within ${max_wait}s"
            return 1
        fi
    done
    success "$name is ready on port $port"
}

kill_port() {
    local pids
    pids=$(lsof -ti ":$1" 2>/dev/null || true)
    [ -n "$pids" ] && echo "$pids" | xargs kill -9 2>/dev/null || true
    sleep 0.5
}

cleanup() {
    log "Cleaning up..."
    kill_port 3000
    docker compose -f "$BENCH_DIR/docker-compose.yml" --profile bfe --profile pingora down 2>/dev/null || true
    docker compose -f "$BENCH_DIR/docker-compose.yml" down 2>/dev/null || true
}
trap cleanup EXIT

# ─── wrk ──────────────────────────────────────────────────────────────
run_wrk() {
    local name=$1 port=$2 label=$3 conns=$4
    local out="$RESULTS_RUN_DIR/${name}_wrk_${label}.txt"
    log "  wrk: $label (${conns}c, ${THREADS}t, $DURATION)..."
    wrk -t"$THREADS" -c"$conns" -d"$DURATION" --latency "http://127.0.0.1:${port}/" > "$out" 2>&1
    local rps=$(grep "Requests/sec:" "$out" | awk '{print $2}')
    local avg=$(grep "Latency" "$out" | head -1 | awk '{print $2}')
    local p99=$(grep "99%" "$out" | awk '{print $2}')
    echo -e "    ${GREEN}RPS:${NC} $rps  ${GREEN}Avg:${NC} $avg  ${GREEN}P99:${NC} $p99"
}

# ─── hey ──────────────────────────────────────────────────────────────
run_hey() {
    local name=$1 port=$2 label=$3 conns=$4
    local out="$RESULTS_RUN_DIR/${name}_hey_${label}.txt"
    log "  hey: $label (${conns}c, $DURATION)..."
    hey -z "$DURATION" -c "$conns" "http://127.0.0.1:${port}/" > "$out" 2>&1
    local rps=$(grep "Requests/sec:" "$out" | awk '{print $2}')
    local avg=$(grep "Average:" "$out" | head -1 | awk '{print $2}')
    local p99=$(grep "99% in" "$out" | awk '{print $3}')
    echo -e "    ${GREEN}RPS:${NC} $rps  ${GREEN}Avg:${NC} ${avg}  ${GREEN}P99:${NC} ${p99}"
}

# ─── vegeta ───────────────────────────────────────────────────────────
run_vegeta() {
    local name=$1 port=$2 label=$3 rate=$4
    local out="$RESULTS_RUN_DIR/${name}_vegeta_${label}.txt"
    log "  vegeta: $label (${rate} req/s, $DURATION)..."
    echo "GET http://127.0.0.1:${port}/" | \
        vegeta attack -rate="$rate" -duration="$DURATION" | \
        vegeta report -type=text > "$out" 2>&1
    local throughput=$(grep "Throughput:" "$out" | awk '{print $2}')
    local mean=$(grep "mean" "$out" | awk '{print $2, $3}')
    local p99=$(grep "99th" "$out" | awk '{print $2, $3}')
    echo -e "    ${GREEN}Throughput:${NC} $throughput  ${GREEN}Mean:${NC} $mean  ${GREEN}P99:${NC} $p99"
}

# ─── Run all tests for one LB ────────────────────────────────────────
benchmark_lb() {
    local name=$1 port=$2
    header "Benchmarking: $name (port $port)"

    log "Warming up ${WARM_UP}s..."
    wrk -t2 -c10 -d"${WARM_UP}s" "http://127.0.0.1:${port}/" > /dev/null 2>&1

    echo ""
    log "${BOLD}Test 1: Low concurrency (10c — baseline latency)${NC}"
    run_wrk "$name" "$port" "low" 10
    run_hey "$name" "$port" "low" 10

    echo ""
    log "${BOLD}Test 2: Medium concurrency (100c — typical prod)${NC}"
    run_wrk "$name" "$port" "medium" "$CONNECTIONS"
    run_hey "$name" "$port" "medium" "$CONNECTIONS"

    echo ""
    log "${BOLD}Test 3: High concurrency (1000c — stress)${NC}"
    run_wrk "$name" "$port" "high" "$HIGH_CONNECTIONS"
    run_hey "$name" "$port" "high" "$HIGH_CONNECTIONS"

    echo ""
    log "${BOLD}Test 4: Constant rate (latency under load)${NC}"
    run_vegeta "$name" "$port" "5k" 5000
    run_vegeta "$name" "$port" "10k" 10000

    success "Completed: $name"
}

# =============================================================================
# MAIN
# =============================================================================
TARGET="${1:-all}"

header "Hertz-L7LB Benchmarking Suite"
echo "  Comparing: Hertz-L7LB vs Pingora vs BFE"
echo "  Date: $(date)"

mkdir -p "$RESULTS_RUN_DIR"
log "Results → $RESULTS_RUN_DIR"

# Save system info
{ uname -a; echo ""; lscpu | head -15; echo ""; free -h; } > "$RESULTS_RUN_DIR/system_info.txt"

# ─── Start Backends ──────────────────────────────────────────────────
header "Starting Backend Servers"
docker compose -f "$BENCH_DIR/docker-compose.yml" up -d backend-1 backend-2 backend-3
sleep 2
wait_for_port 8081 "Backend-1"
wait_for_port 8082 "Backend-2"
wait_for_port 8083 "Backend-3"

# ─── Hertz (native binary) ───────────────────────────────────────────
if [ "$TARGET" = "all" ] || [ "$TARGET" = "hertz" ]; then
    header "Starting Hertz-L7LB (native)"
    kill_port 3000
    HERTZ_BIN="$PROJECT_DIR/Hertz-L7LB/target/release/hertz-l7lb"
    [ ! -f "$HERTZ_BIN" ] && HERTZ_BIN="$PROJECT_DIR/Hertz-L7LB/target/debug/hertz-l7lb"
    if [ -f "$HERTZ_BIN" ]; then
        "$HERTZ_BIN" "$BENCH_DIR/configs/hertz/config.toml" &
        HERTZ_PID=$!
        wait_for_port 3000 "Hertz-L7LB"
        sleep 2
        benchmark_lb "hertz" 3000
        kill $HERTZ_PID 2>/dev/null || true
    else
        error "Hertz binary not found. Run ./scripts/build_all.sh first."
    fi
fi

# ─── Pingora (Docker — optional) ──────────────────────────────────────
if [ "$TARGET" = "all" ] || [ "$TARGET" = "pingora" ]; then
    if docker compose -f "$BENCH_DIR/docker-compose.yml" --profile pingora up -d pingora 2>/dev/null && \
       wait_for_port 6188 "Pingora"; then
        sleep 2
        benchmark_lb "pingora" 6188
        docker compose -f "$BENCH_DIR/docker-compose.yml" --profile pingora stop pingora 2>/dev/null || true
    else
        warn "Pingora not available — skipping (run ./scripts/build_all.sh to build it)"
    fi
fi

# ─── BFE (Docker) ────────────────────────────────────────────────────
if [ "$TARGET" = "all" ] || [ "$TARGET" = "bfe" ]; then
    header "Starting BFE (Docker)"
    docker compose -f "$BENCH_DIR/docker-compose.yml" --profile bfe up -d bfe
    wait_for_port 8080 "BFE"
    sleep 2
    benchmark_lb "bfe" 8080
    docker compose -f "$BENCH_DIR/docker-compose.yml" --profile bfe stop bfe
fi

# ─── Report ───────────────────────────────────────────────────────────
header "Generating Report"
"$SCRIPT_DIR/generate_report.sh" "$RESULTS_RUN_DIR"

header "Done!"
echo -e "  Results: ${GREEN}$RESULTS_RUN_DIR${NC}"
echo -e "  Report:  ${GREEN}$RESULTS_RUN_DIR/REPORT.md${NC}"
