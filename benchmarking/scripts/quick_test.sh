#!/usr/bin/env bash
# =============================================================================
# quick_test.sh — Quick smoke test to verify each LB is working
#
# Usage: ./scripts/quick_test.sh
# =============================================================================
set -euo pipefail

GREEN='\033[0;32m'
RED='\033[0;31m'
NC='\033[0m'

pass() { echo -e "  ${GREEN}✓ PASS${NC} $*"; }
fail() { echo -e "  ${RED}✗ FAIL${NC} $*"; }

echo "═══════════════════════════════════════════════════"
echo "  Quick Connectivity Test"
echo "═══════════════════════════════════════════════════"

# Test backends
echo ""
echo "Backends:"
for port in 8081 8082 8083; do
    if curl -sf "http://127.0.0.1:${port}/" > /dev/null 2>&1; then
        pass "Backend on port $port"
    else
        fail "Backend on port $port (not responding)"
    fi
done

# Test Hertz
echo ""
echo "Load Balancers:"
if curl -sf "http://127.0.0.1:3000/" > /dev/null 2>&1; then
    pass "Hertz-L7LB on port 3000"
    echo "       Response: $(curl -s http://127.0.0.1:3000/ | head -c 80)"
else
    fail "Hertz-L7LB on port 3000 (not responding)"
fi

# Test Pingora
if curl -sf "http://127.0.0.1:6188/" > /dev/null 2>&1; then
    pass "Pingora on port 6188"
    echo "       Response: $(curl -s http://127.0.0.1:6188/ | head -c 80)"
else
    fail "Pingora on port 6188 (not responding)"
fi

# Test BFE
if curl -sf -H "Host: localhost" "http://127.0.0.1:8080/" > /dev/null 2>&1; then
    pass "BFE on port 8080"
    echo "       Response: $(curl -s -H "Host: localhost" http://127.0.0.1:8080/ | head -c 80)"
else
    fail "BFE on port 8080 (not responding)"
fi

echo ""
echo "═══════════════════════════════════════════════════"
