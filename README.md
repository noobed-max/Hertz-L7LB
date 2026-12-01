# Hertz-L7LB

**Hertz-L7LB** is a Layer 7 (HTTP/1.1) load balancer in Rust. Its data plane runs on
**Tokio with io_uring** (`tokio-uring`): one worker thread per core, each with its own
`SO_REUSEPORT` listener and io_uring instance, relaying request and response bodies with **zero
userspace copies**. It adds expression-based routing, four balancing strategies, health checks with
circuit breakers, **zero-downtime hot reload**, and **OpenTelemetry tracing with W3C trace-context
propagation**.

Measured on one laptop (i7-9750H, Linux 6.14, loopback, 2 worker cores):
**sub-millisecond P99 up to 20,000 req/s** and **110,000 concurrent connections** with zero
errors. Details, methodology and caveats: [`benchmarking/RESULTS.md`](./benchmarking/RESULTS.md).

## Features

### Data plane
- **io_uring engine (default, Linux 5.11+)**: each worker is an OS thread pinned to a core running
  a `tokio-uring` runtime (a Tokio current-thread runtime whose socket I/O goes through an
  io_uring instance owned by that thread). Falls back to the epoll engine automatically if
  io_uring is unavailable (for example blocked by a container seccomp profile).
- **Zero-copy relay**: io_uring operations own their buffers, so a buffer filled by a `read` on one
  socket is handed unchanged to a `write` on the other. Request bodies, response heads and response
  bodies are never `memcpy`'d in userspace; only the rewritten request head is serialized, and it is
  sent together with already-buffered body bytes in one `writev`.
- **Thread-per-core, shared-nothing**: per-worker listeners (`SO_REUSEPORT`, kernel load
  distribution), per-worker backend connection pools and buffer pools; no locks on the hot path.
- **100k+ concurrent connections**: idle connections hold a 1 KiB buffer (grown on demand, shrunk
  back after use), the open-file limit is raised at startup, and backend connections are capped per
  backend per worker so request bursts queue instead of overflowing the backend's accept queue.
- **HTTP/1.1 proxying**: keep-alive, pipelining, chunked and `Content-Length` bodies in both
  directions, `Expect: 100-continue`, interim 1xx responses, hop-by-hop header removal,
  `X-Forwarded-For`, rejection of ambiguous framing (TE+CL, conflicting CL), and one safe retry of
  idempotent requests when a pooled backend connection turns out to be closed.
- **Timeouts**: idle keep-alive, request-head (slowloris), backend connect, backend response.
- **epoll engine**: Tokio + hyper, same routing, reload and tracing; used as the fallback.

### Load balancing and health
- Strategies: **round robin**, **least connections**, **IP hash**, **peak EWMA**.
- **Active health checks** (HTTP probes) and **per-backend circuit breakers**.
- Backends keep their identity, health and latency statistics across reloads.

### Routing
- First-match route table with path-prefix matchers or a compiled **expression language**:
  `path:/api AND method:POST`, `header:X-Region == eu`, `query:v == 2`, `path_regex:^/u/\d+$`,
  `NOT`, `OR`, parentheses. Expressions compile once at load time.

### Hot reload (zero-downtime)
- Edit the config file while running. The watcher debounces editor saves, validates the new file
  (an invalid file is logged and ignored), rebuilds routes, backends, strategies, matchers, rate
  limits and health-check settings, and publishes them with one atomic pointer swap (`ArcSwap`).
- Every request uses one snapshot from start to finish; listeners and open connections are never
  touched, so nothing is dropped. `[server]` and `[telemetry]` changes need a restart (logged).

### Observability
- **OpenTelemetry**: OTLP/gRPC span export with parent-based sampling; each request gets a server
  span parented on the client's `traceparent`, and that span's context is injected into the request
  sent to the backend, so backend spans join the client's trace.
- **Prometheus** metrics on the admin address (`/metrics`): requests by route and status class,
  request duration per route, backend response time. Handles are registered once, so recording a
  request does not format label strings.

### Rate limiting
- Per-client-IP token bucket (`token_bucket`), or `none`.

### Not implemented
TLS termination, HTTP/2, and protocol upgrades (WebSocket) are not implemented. The io_uring engine
answers upgrade requests with `501`.

## Benchmarks

Single machine, loopback, every process pinned to its own physical cores (2 load-balancer workers),
open-loop constant-rate load with coordinated-omission correction. P99 latency, two runs:

| Rate (req/s) | Direct to backend | **Hertz io_uring** | Hertz epoll |
|---|---|---|---|
| 5,000 | 218 / 363 µs | **375 / 318 µs** | 410 µs / 4.0 ms |
| 10,000 | 202 / 361 µs | **482 / 817 µs** | 417 µs / 2.9 ms |
| 20,000 | 401 / 482 µs | **578 / 755 µs** | 3.1 / 7.4 ms |
| 40,000 | 983 / 920 µs | 1.25 / 3.36 ms | 69 / 59 ms |

Concurrent connections (io_uring engine, 2 workers): **110,000 connections held open at once,
0 connect errors, 325,929 requests served, 0 failures**, load balancer RSS 809 MiB.

Reproduce:
```bash
cd Hertz-L7LB && cargo build --release --bins && cd ..
./benchmarking/local/bench_latency.sh            # 5k/10k/20k/40k req/s, three setups
./benchmarking/local/bench_connections.sh        # 110k concurrent connections
```
The `benchmarking/` Docker suite compares against Pingora; its numbers in
`benchmarking/README.md` predate the io_uring engine.

## Getting started

Requirements: Rust 1.85+, Linux 5.11+ for the io_uring engine (other platforms use epoll).

```bash
cd Hertz-L7LB
cargo build --release
cargo test                      # unit, integration and end-to-end tests (both engines)
./target/release/hertz-l7lb config.toml
```

Tools built alongside the load balancer:
- `hertz-backend`: a small, fast HTTP/1.1 backend for tests and benchmarks.
- `hertz-loadgen`: `latency` (fixed-rate, coordinated-omission corrected) and `connections`
  (hold N concurrent connections) modes.

`docker-compose.yml` starts the load balancer with Jaeger and Prometheus.

## Configuration

```toml
[server]
listen_addr = "0.0.0.0:3000"
workers = 4                          # default: number of CPUs
admin_addr = "0.0.0.0:9090"          # Prometheus /metrics
engine = "io_uring"                  # or "epoll"
idle_timeout_ms = 60000              # idle keep-alive client connections
header_timeout_ms = 10000            # complete request head after its first byte
upstream_connect_timeout_ms = 1000
upstream_timeout_ms = 30000          # max gap between bytes from a backend
max_upstream_per_backend = 256       # open backend connections per backend, per worker
max_idle_upstream_per_backend = 256  # idle keep-alive backend connections kept, per worker

[[routes]]                           # evaluated top to bottom, first match wins
name = "uploads"
expression = "method:POST AND path:/upload"
strategy = "least_conn"              # round_robin | least_conn | ip_hash | peak_ewma
[[routes.backends]]
addr = "127.0.0.1:8083"
weight = 1

[[routes]]
name = "default"
path_prefix = "/"
[[routes.backends]]
addr = "127.0.0.1:8080"

[health_check]
interval_secs = 10
timeout_ms = 3000
failure_threshold = 5
path = "/health"

[rate_limit]
strategy = "token_bucket"            # or "none"
limit = 100                          # requests per second per client IP
burst = 150

[telemetry]
otel_enabled = false
otel_endpoint = "http://localhost:4317"
prometheus_enabled = true
sample_rate = 0.1                    # root traces; incoming sampled traces are always kept
```

## Project structure

```
Hertz-L7LB/
├── src/
│   ├── uring/         # io_uring engine: workers, zero-copy connection relay, pools
│   ├── proxy/         # epoll engine (Tokio + hyper)
│   ├── http1.rs       # HTTP/1.1 head parsing, body framing, chunked tracking, head rewriting
│   ├── state.rs       # hot-reloadable runtime state (ArcSwap)
│   ├── server.rs      # startup, engine selection, shutdown
│   ├── config/        # TOML config and the file watcher
│   ├── router/        # route table and expression compiler
│   ├── balancer/      # round robin, least connections, IP hash, peak EWMA
│   ├── health/        # active health checks and circuit breakers
│   ├── ratelimit/     # token bucket
│   ├── runtime/       # SO_REUSEPORT listeners, pinned worker threads, fd limit
│   ├── telemetry/     # tracing, OTLP export, trace propagation, Prometheus metrics
│   └── bin/           # hertz-backend, hertz-loadgen
├── tests/             # integration and end-to-end tests
└── benches/           # criterion micro-benchmarks
```
