#!/usr/bin/env bash
# =============================================================================
# generate_report.sh — Parse benchmark results and generate a Markdown report
# =============================================================================
set -euo pipefail

RESULTS_DIR="${1:-.}"

# ─── Helper: Extract metrics from wrk output ─────────────────────────
extract_wrk() {
    local file="$1"
    if [ ! -f "$file" ] || [ ! -s "$file" ]; then
        echo "N/A|N/A|N/A|N/A|N/A"
        return
    fi
    # Check for connection errors (no valid data)
    if grep -q "unable to connect" "$file" 2>/dev/null; then
        echo "FAIL|FAIL|FAIL|FAIL|conn refused"
        return
    fi
    local rps lat_avg lat_p50 lat_p99 errors
    rps=$(grep "Requests/sec:" "$file" 2>/dev/null | awk '{print $2}' || echo "N/A")
    lat_avg=$(grep "Latency" "$file" 2>/dev/null | head -1 | awk '{print $2}' || echo "N/A")
    # Anchor to start-of-line to avoid matching "82.50%" in Req/Sec line
    lat_p50=$(grep -E '^\s+50%' "$file" 2>/dev/null | awk '{print $2}' || echo "N/A")
    lat_p99=$(grep -E '^\s+99%' "$file" 2>/dev/null | awk '{print $2}' || echo "N/A")
    # Count error lines (Socket errors or Non-2xx)
    local socket_errs non2xx
    socket_errs=$(grep "Socket errors:" "$file" 2>/dev/null | head -1 || echo "")
    non2xx=$(grep "Non-2xx" "$file" 2>/dev/null | head -1 | grep -oP '\d+' | tail -1 || echo "")
    if [ -n "$non2xx" ] && [ "$non2xx" -gt 0 ] 2>/dev/null; then
        errors="$non2xx non-2xx"
    elif [ -n "$socket_errs" ]; then
        errors="socket errs"
    else
        errors="0"
    fi
    echo "$rps|$lat_avg|$lat_p50|$lat_p99|$errors"
}

# ─── Helper: Extract metrics from hey output ─────────────────────────
extract_hey() {
    local file="$1"
    if [ ! -f "$file" ] || [ ! -s "$file" ]; then
        echo "N/A|N/A|N/A"
        return
    fi
    local rps lat_avg lat_p99
    rps=$(grep "Requests/sec:" "$file" 2>/dev/null | awk '{printf "%.2f", $2}' || echo "N/A")
    # hey: "  Average:	0.0006 secs"
    lat_avg=$(grep "Average:" "$file" 2>/dev/null | head -1 | awk '{print $2}' || echo "N/A")
    # hey: "  99% in 0.0010 secs" or "  99%% in 0.0010 secs"
    lat_p99=$(grep -E '99%' "$file" 2>/dev/null | head -1 | awk '{for(i=1;i<=NF;i++){if($i ~ /^[0-9]+\./){print $i; exit}}}' || echo "N/A")
    # Check for errors
    local err_line
    err_line=$(grep "Error distribution:" "$file" 2>/dev/null || echo "")
    if [ -n "$err_line" ]; then
        local err_count
        err_count=$(grep -A1 "Error distribution:" "$file" 2>/dev/null | tail -1 | grep -oP '^\s*\[(\d+)\]' | grep -oP '\d+' || echo "")
        if [ -n "$err_count" ] && [ "$err_count" -gt 0 ] 2>/dev/null; then
            rps="FAIL"
            lat_avg="conn refused"
            lat_p99="-"
        fi
    fi
    echo "$rps|$lat_avg|$lat_p99"
}

# ─── Helper: Extract metrics from vegeta output ──────────────────────
# vegeta report -type=text format:
#   Requests      [total, rate, throughput]         150000, 5000.03, 4999.98
#   Latencies     [min, mean, 50, 90, 95, 99, max]  94.715µs, 314.084µs, ...
#   Success       [ratio]                           100.00%
extract_vegeta() {
    local file="$1"
    if [ ! -f "$file" ] || [ ! -s "$file" ]; then
        echo "N/A|N/A|N/A|N/A"
        return
    fi
    local throughput lat_mean lat_p99 success

    # Throughput is the 3rd value on the Requests line
    throughput=$(grep "^Requests" "$file" 2>/dev/null | awk '{gsub(/,/, ""); print $6}' || echo "N/A")

    # Latencies line: [min, mean, 50, 90, 95, 99, max]  val1, val2, val3, val4, val5, val6, val7
    # mean is index 2, 99 is index 6
    local latency_line
    latency_line=$(grep "^Latencies" "$file" 2>/dev/null || echo "")
    if [ -n "$latency_line" ]; then
        # Extract all values after the bracket: "94.715µs, 314.084µs, 266.151µs, ..."
        local values
        values=$(echo "$latency_line" | sed 's/.*\]  *//' | tr ',' '\n' | sed 's/^ *//')
        lat_mean=$(echo "$values" | sed -n '2p' | tr -d ' ')
        lat_p99=$(echo "$values" | sed -n '6p' | tr -d ' ')
    else
        lat_mean="N/A"
        lat_p99="N/A"
    fi

    success=$(grep "^Success" "$file" 2>/dev/null | awk '{print $NF}' || echo "N/A")

    echo "$throughput|$lat_mean|$lat_p99|$success"
}

# ─── Pretty name for LB ──────────────────────────────────────────────
lb_name() {
    case "$1" in
        hertz)   echo "Hertz-L7LB" ;;
        pingora) echo "Pingora" ;;
        bfe)     echo "BFE" ;;
        *)       echo "$1" ;;
    esac
}

# ─── Generate Report ─────────────────────────────────────────────────
REPORT="$RESULTS_DIR/REPORT.md"

cat > "$REPORT" << 'HEADER'
# 🏁 Hertz-L7LB Benchmark Report

**Comparing: Hertz-L7LB vs Pingora (Cloudflare) vs BFE (Baidu)**

## 📋 Test Environment

HEADER

# Add system info
if [ -f "$RESULTS_DIR/system_info.txt" ]; then
    echo '```' >> "$REPORT"
    cat "$RESULTS_DIR/system_info.txt" >> "$REPORT"
    echo '```' >> "$REPORT"
fi

echo "" >> "$REPORT"

# ─── wrk Results Table ────────────────────────────────────────────────
cat >> "$REPORT" << 'TABLE_HEADER'
## 📊 Results: wrk (burst throughput)

| Load Balancer | Concurrency | Requests/sec | Avg Latency | P50 | P99 | Errors |
|---|---|---|---|---|---|---|
TABLE_HEADER

for lb in hertz pingora bfe; do
    for level in low medium high; do
        file="$RESULTS_DIR/${lb}_wrk_${level}.txt"
        if [ -f "$file" ]; then
            IFS='|' read -r rps lat_avg lat_p50 lat_p99 errors <<< "$(extract_wrk "$file")"
            case "$level" in
                low)    conc_label="Low (10c)" ;;
                medium) conc_label="Medium (100c)" ;;
                high)   conc_label="High (1000c)" ;;
            esac
            printf "| %-12s | %-16s | %-12s | %-11s | %-8s | %-8s | %-14s |\n" \
                "$(lb_name "$lb")" "$conc_label" "$rps" "$lat_avg" "$lat_p50" "$lat_p99" "$errors" >> "$REPORT"
        fi
    done
done

echo "" >> "$REPORT"

# ─── hey Results Table ────────────────────────────────────────────────
cat >> "$REPORT" << 'TABLE_HEADER2'
## 📊 Results: hey (sustained load)

| Load Balancer | Concurrency | Requests/sec | Avg Latency | P99 Latency |
|---|---|---|---|---|
TABLE_HEADER2

for lb in hertz pingora bfe; do
    for level in low medium high; do
        file="$RESULTS_DIR/${lb}_hey_${level}.txt"
        if [ -f "$file" ]; then
            IFS='|' read -r rps lat_avg lat_p99 <<< "$(extract_hey "$file")"
            case "$level" in
                low)    conc_label="Low (10c)" ;;
                medium) conc_label="Medium (100c)" ;;
                high)   conc_label="High (1000c)" ;;
            esac
            printf "| %-12s | %-16s | %-12s | %-14s | %-14s |\n" \
                "$(lb_name "$lb")" "$conc_label" "$rps" "$lat_avg" "$lat_p99" >> "$REPORT"
        fi
    done
done

echo "" >> "$REPORT"

# ─── vegeta Results ──────────────────────────────────────────────────
cat >> "$REPORT" << 'TABLE_HEADER3'
## 📊 Results: vegeta (constant-rate latency)

| Load Balancer | Rate (req/s) | Throughput | Mean Latency | P99 Latency | Success Rate |
|---|---|---|---|---|---|
TABLE_HEADER3

for lb in hertz pingora bfe; do
    for rate in 5k 10k; do
        file="$RESULTS_DIR/${lb}_vegeta_${rate}.txt"
        if [ -f "$file" ]; then
            rps_label=$(echo "$rate" | sed 's/k/,000/')
            IFS='|' read -r throughput lat_mean lat_p99 success <<< "$(extract_vegeta "$file")"
            printf "| %-12s | %-12s | %-10s | %-12s | %-12s | %-12s |\n" \
                "$(lb_name "$lb")" "$rps_label" "$throughput" "$lat_mean" "$lat_p99" "$success" >> "$REPORT"
        fi
    done
done

echo "" >> "$REPORT"

# ─── Analysis ────────────────────────────────────────────────────────
cat >> "$REPORT" << 'FOOTER'
## 🔍 Analysis

### Key Metrics Explained

| Metric | What it measures | Why it matters |
|---|---|---|
| **Requests/sec** | Throughput under burst load | Higher = better |
| **P50 Latency** | Median request latency | Typical user experience |
| **P99 Latency** | Tail latency (worst 1%) | Worst-case user experience |
| **Success Rate** | % of 2xx responses | Must be ~100% under load |

### Test Methodology

1. **Backends**: 3x Nginx containers serving static JSON (isolates LB overhead)
2. **Warm-up**: 5 second warm-up before each test
3. **wrk**: Burst throughput — maximum RPS the LB can handle
4. **hey**: Sustained load — realistic production-like workload
5. **vegeta**: Constant rate — measures latency degradation under fixed load
6. **Concurrency levels**: Low (10), Medium (100), High (1000)

### Tools Used

| Tool | Purpose | Why |
|---|---|---|
| [wrk](https://github.com/wg/wrk) | Max throughput | Industry standard, multithreaded |
| [hey](https://github.com/rakyll/hey) | Sustained load | Detailed latency histogram |
| [vegeta](https://github.com/tsenart/vegeta) | Constant-rate | HDR histogram, no coordinated omission |

---
*Generated by Hertz-L7LB Benchmarking Suite*
FOOTER

echo ""
echo "Report generated: $REPORT"
