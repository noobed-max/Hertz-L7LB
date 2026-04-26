# Hertz-L7LB

**Hertz-L7LB** is a high-performance, production-ready Layer 7 load balancer built with **Rust**, designed for ultra-low latency and maximum throughput. It implements advanced load balancing algorithms, health checking, TLS termination, and a flexible condition-based routing engine, all while providing first-class telemetry support.

## 🚀 Key Features

### 🎯 Core Architecture
- **Ultra-Low Latency**: Optimized for minimal overhead with zero-copy memory patterns
- **Tokio Runtime**: High-performance asynchronous runtime with worker-per-core architecture
- **io_uring Integration**: Native Linux kernel async I/O for maximum performance
- **TCP Connection Pooling**: Reuses persistent connections to backends to reduce latency

### 🌐 Multi-Protocol Support
- **HTTP/1.1**: Standard HTTP/1.1 support
- **HTTP/2**: Full HTTP/2 multiplexing for efficient request handling
- **TLS Termination**: Secure TLS termination with `rustls` and `aws-lc-rs`
- **WebSocket Proxying**: Full-duplex WebSocket support with zero-copy forwarding

### 📊 Load Balancing Algorithms
- **Round Robin**: Distributes traffic evenly across available backends
- **Peak EWMA**: Exponentially weighted moving average to avoid overloaded servers
- **Least Connections**: Routes to the backend with the fewest active connections
- **IP Hash**: Consistent hashing that maps client IPs to specific backends

### 🧪 Health Checking
- **Active Probes**: HTTP/HTTPS health checks at configurable intervals
- **Circuit Breaker**: Automatically stops sending traffic to unhealthy backends
- **Passive Checks**: Monitors connection errors and response times
- **Graceful Recovery**: Gradually reintroduces healthy backends to avoid thundering herd

### 🔒 Security & Performance
- **TLS Termination**: Offload SSL/TLS processing from backend servers
- **Hot Reloading**: Secure hot-reload of configuration without dropping connections
- **Rate Limiting**: Per-client rate limiting with token bucket algorithm
- **Header Validation**: Enforces maximum header size and limits header count

### ⚙️ Routing Engine
- **Condition Expressions**: Powerful expression language for flexible routing logic
- **Header Matching**: Route based on HTTP headers (exact match, prefix, regex)
- **Path Matching**: URL path prefix matching
- **Query Parameters**: Route based on query string parameters
- **Method Routing**: Route based on HTTP method (GET, POST, etc.)
- **Catch-All**: Fallback route for unmatched requests

###  observability
- **OpenTelemetry Integration**: Full OpenTelemetry (OTel) support
- **Metrics Export**: Prometheus metrics via `metrics` crate
- **Tracing**: Structured logging with `tracing` crate
- **Context Propagation**: Automatic trace context propagation across request lifecycle

### ⚡ Advanced Features
- **Vectorized I/O**: Uses `readv`/`writev` for efficient data transfer
- **Buffer Pooling**: Reusable byte buffers to reduce allocations
- **Vectored Headers**: Stores headers in `SmallVec` for stack allocation
- **Error Handling**: Comprehensive error handling with custom error types

## 📊 Benchmarks

Hertz-L7LB has been benchmarked against industry-standard load balancers to ensure production-ready performance. Below is a comparison against **Pingora** (Cloudflare's Rust-based proxy) under various load conditions. 

*Note: BFE was also evaluated but experienced high error rates under stress, so the primary comparison is with Pingora, which successfully handled the load with zero errors.*

### 🚀 Burst Throughput (wrk)
| Load Balancer | Concurrency | Requests/sec | P50 Latency | Errors |
|---|---|---|---|---|
| Hertz-L7LB | 100 | 16,338.11 | 7.09ms | 0 |
| Pingora | 100 | 22,879.13 | 4.35ms | 0 |

### ⏱️ Constant-Rate Latency (vegeta at 5,000 req/s)
| Load Balancer | Mean Latency | P99 Latency | Success Rate |
|---|---|---|---|
| Hertz-L7LB | 320.56µs | 1.57ms | 100% |
| Pingora | 318.39µs | 2.40ms | 100% |

Hertz-L7LB matches Pingora closely in zero-error latency (both ~320µs mean latency at 5k RPS), making it highly competitive for ultra-low latency workloads.

### 📐 Benchmark Architecture

```text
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

For full details and reproduction steps, see the [Benchmarking Suite](./benchmarking/README.md).

## 🛠️ Getting Started

### Prerequisites
- **Rust**: 1.85.1 or higher
- **Linux**: 5.11+ kernel for io_uring support (optimized mode)

### Installation

1. **Clone the repository**
   ```bash
   git clone <repository-url>
   cd Hertz-L7LB
   ```

2. **Build the project**
   ```bash
   cargo build
   ```

3. **Run tests**
   ```bash
   cargo test
   ```

### Quick Start

#### 1. Create a configuration file
Create a TOML configuration file (e.g., `config.toml`) with the desired settings:

```toml
[server]
listen_addr = "[IP_ADDRESS]"
max_clients = 2048
max_idle_duration_ms = 60000

[tls]
cert_file = "/path/to/cert.pem"
key_file = "/path/to/key.pem"

[load_balancer]
backends = [
    { id = "server-1", addr = "[IP_ADDRESS]", weight = 1 },
    { id = "server-2", addr = "[IP_ADDRESS]", weight = 1 },
    { id = "server-3", addr = "[IP_ADDRESS]", weight = 1 },
]
strategy = "peak_ewma"

[health_checks]
enabled = true
interval_ms = 5000
timeout_ms = 2000
max_retries = 3

[rate_limit]
burst_limit = 100
refill_interval_ms = 1000

[telemetry]
enabled = true
endpoint = "http://[IP_ADDRESS]/v1/traces"
```

#### 2. Run with configuration

```bash
cargo run -- --config config.toml
```

#### 3. Use Docker

The project includes a `docker-compose.yml` for easy deployment with observability tools:

```bash
# Start with Jaeger and Prometheus
docker-compose up -d

# View logs
docker-compose logs -f

# Stop and remove
docker-compose down
```

### Example Usage

#### Basic HTTP server
```bash
cargo run -- --config ./examples/basic-http.toml
```

#### TLS-terminated server
```bash
cargo run -- --config ./examples/tls-termination.toml
```

#### Advanced routing
```bash
cargo run -- --config ./examples/advanced-routing.toml
```

## 📁 Project Structure

```
Hertz-L7LB/
├── src/
│   ├── config/        # Configuration management and hot-reload
│   ├── balancer/      # Load balancing algorithms
│   ├── circuit/       # Circuit breaker implementation
│   ├── health/        # Health checking and probes
│   ├── proxy/         # HTTP/WebSocket proxy implementation
│   ├── protocol/      # Protocol detection and handling
│   ├── runtime/       # Tokio runtime and worker management
│   ├── router/        # Routing engine with condition expressions
│   ├── telemetry/     # OpenTelemetry metrics and tracing
│   ├── tls/           # TLS termination with rustls
│   └── main.rs        # Application entry point
├── examples/          # Sample configuration files
├── benches/           # Benchmarks using criterion
└── tests/             # Unit and integration tests
```

## 📋 Configuration Reference

### `[server]`
- `listen_addr` (string): Address to listen on (e.g., `"[IP_ADDRESS]"`)
- `max_clients` (u32): Maximum number of concurrent connections (default: 2048)
- `max_idle_duration_ms` (u64): Max idle connection duration in ms (default: 60000)

### `[tls]`
- `cert_file` (string): Path to TLS certificate file
- `key_file` (string): Path to TLS private key file
- `http2_enabled` (bool): Enable HTTP/2 support (default: true)
- `ocsp_stapling_enabled` (bool): Enable OCSP stapling (default: true)

### `[load_balancer]`
- `backends` (array): Array of backend server configurations
  - `id` (string): Unique backend identifier
  - `addr` (string): Backend address (e.g., `"[IP_ADDRESS]"`)
  - `weight` (u32): Load balancing weight (default: 1)
- `strategy` (string): Load balancing strategy (`round_robin`, `peak_ewma`, `least_connections`, `ip_hash`) (default: `peak_ewma`)

### `[health_checks]`
- `enabled` (bool): Enable health checks (default: true)
- `interval_ms` (u64): Health check interval in milliseconds (default: 5000)
- `timeout_ms` (u64): Health check timeout in milliseconds (default: 2000)
- `max_retries` (u32): Number of retries before marking as unhealthy (default: 
