#!/usr/bin/env bash
# =============================================================================
# build_all.sh — Build Hertz-L7LB + pull/build Docker images for competitors
# Skips anything that's already built or fails to build.
# =============================================================================
set -uo pipefail  # NO set -e: we handle errors ourselves

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BENCH_DIR="$(dirname "$SCRIPT_DIR")"
PROJECT_DIR="$(dirname "$BENCH_DIR")"

GREEN='\033[0;32m'
RED='\033[0;31m'
YELLOW='\033[1;33m'
CYAN='\033[0;36m'
BOLD='\033[1m'
NC='\033[0m'

header() {
    echo ""
    echo -e "${BOLD}${CYAN}═══════════════════════════════════════════════════════${NC}"
    echo -e "${BOLD}${CYAN}  $*${NC}"
    echo -e "${BOLD}${CYAN}═══════════════════════════════════════════════════════${NC}"
}

# ─── Load custom storage env if configured ──────────────────────────
if [ -f "$BENCH_DIR/.docker_env" ]; then
    # shellcheck disable=SC1091
    source "$BENCH_DIR/.docker_env"
    echo -e "${GREEN}✓${NC} Using custom Docker storage: ${DOCKER_DATA_PATH:-default}"
fi

# ─── 1. Build Hertz-L7LB ─────────────────────────────────────────────
header "Building Hertz-L7LB (cargo build --release)"

HERTZ_BIN="$PROJECT_DIR/Hertz-L7LB/target/release/hertz-l7lb"
if [ -f "$HERTZ_BIN" ]; then
    echo -e "${GREEN}✓${NC} Hertz-L7LB already built ($(ls -lh "$HERTZ_BIN" | awk '{print $5}'))"
else
    cd "$PROJECT_DIR/Hertz-L7LB"
    cargo build --release 2>&1 | tail -3
    if [ -f "$HERTZ_BIN" ]; then
        echo -e "${GREEN}✓${NC} Hertz-L7LB: $(ls -lh "$HERTZ_BIN" | awk '{print $5}')"
    else
        echo -e "${RED}✗${NC} Hertz-L7LB build failed"
    fi
fi

# ─── 2. BFE Docker image ─────────────────────────────────────────────
header "BFE Docker image"

if docker image inspect bfenetworks/bfe &>/dev/null; then
    echo -e "${GREEN}✓${NC} BFE image already pulled — skipping"
else
    docker pull bfenetworks/bfe 2>&1 | tail -3
    echo -e "${GREEN}✓${NC} BFE Docker image ready"
fi

# ─── 3. Pingora Docker image (optional) ──────────────────────────────
header "Pingora Docker image (optional)"

if docker image inspect benchmarking-pingora &>/dev/null 2>&1 || \
   docker image inspect bench-pingora &>/dev/null 2>&1; then
    echo -e "${GREEN}✓${NC} Pingora image already built — skipping"
else
    echo -e "${YELLOW}→${NC} Building Pingora in Docker (this may take a few minutes)..."
    echo -e "${YELLOW}  Full build log: $BENCH_DIR/pingora_build.log${NC}"
    cd "$BENCH_DIR"
    if docker compose build --no-cache pingora 2>&1 | tee "$BENCH_DIR/pingora_build.log"; then
        echo -e "${GREEN}✓${NC} Pingora Docker image ready"
    else
        echo -e "${YELLOW}⚠${NC} Pingora build failed — skipping (will benchmark Hertz vs BFE only)"
        echo -e "${YELLOW}  See full log: $BENCH_DIR/pingora_build.log${NC}"
    fi
fi

# ─── Summary ─────────────────────────────────────────────────────────
header "Build Summary"
echo ""
printf "  %-15s" "Hertz-L7LB:"
[ -f "$HERTZ_BIN" ] && echo -e "${GREEN}Ready${NC} (native, $(ls -lh "$HERTZ_BIN" | awk '{print $5}'))" || echo -e "${RED}Not built${NC}"

printf "  %-15s" "BFE:"
docker image inspect bfenetworks/bfe &>/dev/null && echo -e "${GREEN}Ready${NC} (Docker)" || echo -e "${RED}Not available${NC}"

printf "  %-15s" "Pingora:"
if docker image inspect benchmarking-pingora &>/dev/null 2>&1 || \
   docker image inspect bench-pingora &>/dev/null 2>&1; then
    echo -e "${GREEN}Ready${NC} (Docker)"
else
    echo -e "${YELLOW}Skipped${NC}"
fi
echo ""
echo -e "Run ${GREEN}./scripts/run_benchmarks.sh${NC} to start"
