# 🏁 Hertz-L7LB Benchmarking Suite

**Benchmark Hertz-L7LB against Pingora (Cloudflare) and BFE (Baidu)**

This suite provides a fair, apples-to-apples performance comparison of three production-grade load balancers using industry-standard HTTP benchmarking tools.

## 📐 Architecture

```
                         ┌──────────────────────┐
                         │   Benchmark Client    │
                         │  (wrk / hey / vegeta) │
                         └──────────┬───────────┘
                                    │
                    ┌───────────────┼───────────────┐
                    │               │               │
              ┌─────▼─────┐  ┌─────▼─────┐  ┌─────▼─────┐
              │ Hertz-L7LB│  │  Pingora   │  │    BFE    │
              │  :3000    │  │   :6188    │  │   :8080   │
              │  (Rust)   │  │   (Rust)   │  │   (Go)    │
              └─────┬─────┘  └─────┬─────┘  └─────┬─────┘
                    │               │               │
                    └───────────────┼───────────────┘
                                    │
                    ┌───────────────┼───────────────┐
                    │               │               │
              ┌─────▼─────┐  ┌─────▼─────┐  ┌─────▼─────┐
              │  Nginx    │  │  Nginx    │  │  Nginx    │
              │  :8081    │  │  :8082    │  │  :8083    │
              │ (Docker)  │  │ (Docker)  │  │ (Docker)  │
              └───────────┘  └───────────┘  └───────────┘
```

**Key design**: All three load balancers proxy to the **same** three Nginx backend containers. This isolates the LB overhead and ensures a fair comparison.

---

## 🚀 Quick Start (5 minutes)

### Step 1: Install benchmarking tools
```bash
cd benchmarking/
./scripts/install_tools.sh
```

This installs:
| Tool | Purpose |
|---|---|
| **wrk** | Maximum burst throughput (multi-threaded) |
| **wrk2** | Constant-throughput with HDR histograms |
| **hey** | Sustained load with detailed latency stats |
| **vegeta** | Constant-rate attack with no coordinated omission |
| **Docker** | Backend server containers |

### Step 2: Build all load balancers
```bash
./scripts/build_all.sh
```

This builds:
- **Hertz-L7LB** → `cargo build --release` (Rust)
- **Pingora proxy** → `cargo build --release` (Rust)  
- **BFE** → `go build` (Go)

### Step 3: Run the full benchmark suite
```bash
./scripts/run_benchmarks.sh
```

Or benchmark a single LB:
```bash
./scripts/run_benchmarks.sh hertz    # Only Hertz-L7LB
./scripts/run_benchmarks.sh pingora  # Only Pingora
./scripts/run_benchmarks.sh bfe      # Only BFE
```

### Step 4: View results
```bash
cat results/<timestamp>/REPORT.md
```

---

## 🛠️ Manual Setup Guide

### Prerequisites

```bash
# Rust (for Hertz + Pingora)
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh

# Go (for BFE)
sudo apt install golang-go

# Docker (for backends)
curl -fsSL https://get.docker.com | sh

# Benchmarking tools
sudo apt install wrk
go install github.com/rakyll/hey@latest
go install github.com/tsenart/vegeta/v12@latest
```

### Start Backend Servers

```bash
cd benchmarking/
docker compose up -d

# Verify
curl http://127.0.0.1:8081/   # Should return JSON
curl http://127.0.0.1:8082/
curl http://127.0.0.1:8083/
```

### Start Hertz-L7LB

```bash
# Build
cd ../Hertz-L7LB
cargo build --release

# Run with benchmark config
./target/release/hertz-l7lb ../benchmarking/configs/hertz/config.toml

# Verify
curl http://127.0.0.1:3000/
```

### Start Pingora

```bash
# Build the benchmark proxy
cd benchmarking/configs/pingora/
cargo build --release

# Run
./target/release/pingora-bench-proxy

# Verify
curl http://127.0.0.1:6188/
```

### Start BFE

```bash
# Build
cd /path/to/bfe
go build -o bfe .

# Run with benchmark config  
mkdir -p /tmp/bfe_log
./bfe -c /path/to/benchmarking/configs/bfe -l /tmp/bfe_log

# Verify (BFE requires Host header for routing)
curl -H "Host: localhost" http://127.0.0.1:8080/
```

---

## 📊 Running Individual Benchmarks

### wrk — Maximum Throughput
```bash
# Low concurrency (baseline latency)
wrk -t4 -c10 -d30s --latency http://127.0.0.1:3000/

# Medium concurrency (typical production)
wrk -t4 -c100 -d30s --latency http://127.0.0.1:3000/

# High concurrency (stress test)
wrk -t4 -c1000 -d30s --latency http://127.0.0.1:3000/
```

### hey — Sustained Load
```bash
# 100 concurrent workers for 30 seconds
hey -z 30s -c 100 http://127.0.0.1:3000/

# 1000 concurrent workers
hey -z 30s -c 1000 http://127.0.0.1:3000/
```

### vegeta — Constant Rate (no coordinated omission)
```bash
# 5000 requests/sec constant rate
echo "GET http://127.0.0.1:3000/" | vegeta attack -rate=5000 -duration=30s | vegeta report

# 10000 requests/sec
echo "GET http://127.0.0.1:3000/" | vegeta attack -rate=10000 -duration=30s | vegeta report

# Generate HDR histogram plot
echo "GET http://127.0.0.1:3000/" | vegeta attack -rate=5000 -duration=30s | vegeta report -type=hdrplot > hdr.txt
```

### wrk2 — Constant Throughput with HDR
```bash
# 5000 req/s target rate
wrk2 -t4 -c100 -d30s -R5000 --latency http://127.0.0.1:3000/
```

---

## 📁 Directory Structure

```
benchmarking/
├── configs/
│   ├── backend/
│   │   ├── nginx.conf           # Optimized Nginx for max throughput
│   │   └── index.html           # Static response
│   ├── hertz/
│   │   └── config.toml          # Hertz-L7LB config (RR, no rate limiting)
│   ├── pingora/
│   │   ├── Cargo.toml           # Pingora benchmark proxy crate
│   │   └── src/main.rs          # Minimal RR proxy using Pingora
│   └── bfe/
│       ├── bfe.conf             # BFE server config
│       ├── server_data_conf/    # Host rules, routes, clusters
│       └── cluster_conf/        # Backend mappings + GSLB
├── scripts/
│   ├── install_tools.sh         # Install wrk, hey, vegeta, Docker
│   ├── build_all.sh             # Build all 3 load balancers
│   ├── run_benchmarks.sh        # Full benchmark suite
│   ├── generate_report.sh       # Parse results → Markdown report
│   └── quick_test.sh            # Connectivity smoke test
├── results/                     # Timestamped benchmark results
│   └── <timestamp>/
│       ├── system_info.txt
│       ├── hertz_*.txt          # wrk/hey/vegeta results
│       ├── pingora_*.txt
│       ├── bfe_*.txt
│       └── REPORT.md            # Generated comparison report
├── docker-compose.yml           # Backend Nginx containers
└── README.md                    # This file
```

---

## 🔬 What's Being Measured

| Metric | Tool | Description |
|---|---|---|
| **Max RPS** | wrk | Absolute maximum requests/sec the LB can handle |
| **P50 Latency** | wrk | Median latency (typical user experience) |
| **P99 Latency** | wrk/vegeta | Tail latency (worst 1% of requests) |
| **P99.9 Latency** | vegeta HDR | Extreme tail latency |
| **Sustained RPS** | hey | Throughput under constant load |
| **Latency under load** | vegeta | Latency at a fixed request rate |
| **Error rate** | all | Non-2xx responses under stress |
| **Connection handling** | wrk (1000c) | How well the LB handles many concurrent connections |

---

## 🧪 Fair Comparison Notes

1. **Same backends**: All LBs proxy to the same 3 Nginx containers
2. **Same strategy**: All use round-robin load balancing
3. **No TLS**: HTTP-only to isolate LB overhead from crypto costs
4. **No extras**: Rate limiting, auth, WAF modules disabled
5. **Release builds**: All compiled with optimizations (`--release` / `-ldflags "-s -w"`)
6. **Same machine**: Everything runs on the same host to eliminate network variance
7. **Warm-up**: 5-second warm-up before each measurement period

---

## 📝 Ports Reference

| Service | Port | Notes |
|---|---|---|
| Hertz-L7LB | 3000 | Main proxy |
| Pingora | 6188 | Main proxy |
| BFE | 8080 | Main proxy (HTTP) |
| BFE Monitor | 8421 | Health/metrics |
| Backend 1 | 8081 | Nginx container |
| Backend 2 | 8082 | Nginx container |
| Backend 3 | 8083 | Nginx container |
