#!/usr/bin/env bash
# =============================================================================
# install_tools.sh — Install all benchmarking tools
# =============================================================================
set -euo pipefail

echo "╔══════════════════════════════════════════════════════════════╗"
echo "║        Hertz-L7LB Benchmarking — Tool Installation          ║"
echo "╚══════════════════════════════════════════════════════════════╝"

# Colors
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
NC='\033[0m'

install_if_missing() {
    local cmd="$1"
    local install_cmd="$2"
    if command -v "$cmd" &>/dev/null; then
        echo -e "${GREEN}✓${NC} $cmd already installed ($(command -v $cmd))"
    else
        echo -e "${YELLOW}→${NC} Installing $cmd..."
        eval "$install_cmd"
        echo -e "${GREEN}✓${NC} $cmd installed"
    fi
}

echo ""
echo "1. System packages..."
sudo apt-get update -qq 2>/dev/null || echo "(apt-get update had warnings — continuing)"
sudo apt-get install -y -qq build-essential git curl wget unzip \
    linux-tools-common linux-tools-generic \
    jq bc netcat-openbsd 2>/dev/null || true

echo ""
echo "2. wrk (HTTP benchmarking tool)..."
install_if_missing "wrk" "
    cd /tmp && git clone https://github.com/wg/wrk.git && cd wrk &&
    make -j\$(nproc) && sudo cp wrk /usr/local/bin/ && cd / && rm -rf /tmp/wrk
"

echo ""
echo "3. wrk2 (constant-throughput variant with latency histograms)..."
if ! command -v wrk2 &>/dev/null; then
    echo -e "${YELLOW}→${NC} Installing wrk2..."
    cd /tmp && git clone https://github.com/giltene/wrk2.git && cd wrk2 &&
    make -j$(nproc) && sudo cp wrk /usr/local/bin/wrk2 && cd / && rm -rf /tmp/wrk2
    echo -e "${GREEN}✓${NC} wrk2 installed"
else
    echo -e "${GREEN}✓${NC} wrk2 already installed"
fi

echo ""
echo "4. hey (Go HTTP load generator)..."
install_if_missing "hey" "go install github.com/rakyll/hey@latest && sudo cp ~/go/bin/hey /usr/local/bin/ 2>/dev/null || true"

echo ""
echo "5. vegeta (HTTP load tester with attack patterns)..."
if ! command -v vegeta &>/dev/null; then
    echo -e "${YELLOW}→${NC} Installing vegeta..."
    go install github.com/tsenart/vegeta/v12@latest
    sudo cp ~/go/bin/vegeta /usr/local/bin/ 2>/dev/null || true
    echo -e "${GREEN}✓${NC} vegeta installed"
else
    echo -e "${GREEN}✓${NC} vegeta already installed"
fi

echo ""
echo "6. Docker & Docker Compose..."
install_if_missing "docker" "curl -fsSL https://get.docker.com | sh && sudo usermod -aG docker \$USER"
install_if_missing "docker-compose" "sudo apt-get install -y docker-compose-plugin 2>/dev/null || true"

echo ""
echo "7. Go (for building BFE)..."
install_if_missing "go" "sudo apt-get install -y golang-go"

echo ""
echo "═══════════════════════════════════════════════════════════════"
echo -e "${GREEN}All tools installed! You can now run ./scripts/run_benchmarks.sh${NC}"
echo "═══════════════════════════════════════════════════════════════"
