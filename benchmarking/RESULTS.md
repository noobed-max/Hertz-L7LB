# Hertz-L7LB benchmark results

Measured 2026-12-02 on a laptop. Raw output, configs and environment for each run are written to
`benchmarking/results/` (git-ignored; rerun the scripts to reproduce). Scripts: `benchmarking/local/bench_latency.sh` and
`benchmarking/local/bench_connections.sh`.

## Environment

- CPU: Intel Core i7-9750H (6 cores / 12 threads, logical CPUs *i* and *i+6* share a core)
- Kernel: Linux 6.14.0-37-generic; `net.core.somaxconn = 4096`
- Everything on one machine over loopback; release build (`lto = "fat"`, `codegen-units = 1`)
- Pinning: load balancer workers on physical cores 0-1 (their hyperthread siblings left idle),
  load generator on cores 2-3, backend (`hertz-backend`, 2 threads) on core 4; core 5 for the OS
- Not an isolated benchmark host: a desktop session and browser were running

## Latency at fixed request rates

`hertz-loadgen latency`: 64 keep-alive connections, open-loop constant rate, 3 s warm-up, 20 s
measured per point, `GET /` with a 2-byte response. Latency is measured from a request's scheduled
send time whenever its connection was still busy with the previous response (so server stalls are
counted, as in wrk2), and from the actual send otherwise (so the generator's own timer jitter is not
blamed on the server). Every run had zero errors and hit the target rate.

P99 (µs), run 1 (`latency-20261202-021927`) / run 2 (`latency-20261202-023829`, final build):

| Rate (req/s) | Direct to backend | Hertz io_uring | Hertz epoll |
|---|---|---|---|
| 5,000 | 218 / 363 | **375 / 318** | 410 / 3,995 |
| 10,000 | 202 / 361 | **482 / 817** | 417 / 2,935 |
| 20,000 | 401 / 482 | **578 / 755** | 3,087 / 7,427 |
| 40,000 | 983 / 920 | 1,248 / 3,355 | 68,735 / 59,359 |

P50 (µs), run 2: direct 105-189, io_uring 224-315, epoll 242-739.

What the numbers support:
- **The io_uring engine keeps P99 under 1 ms up to 20,000 req/s** on 2 worker cores, in both runs.
- At 40,000 req/s it does not: P99 was 1.25 ms and 3.4 ms. The single-core test backend is itself
  close to saturation there (direct P99 0.92-0.98 ms), so this point mostly measures the backend.
- The epoll engine's P99 degrades from 20,000 req/s and collapses at 40,000.
- The proxy adds roughly 120 µs at the median over going direct.
- P99.9 is not sub-millisecond for any setup, including direct to the backend (1-3.5 ms): on this
  machine that tail comes from the environment, not from the proxy.
- Run 2 was noisier than run 1 across all setups (direct P99 at 5,000 req/s rose from 218 to
  363 µs), which is the expected run-to-run variation on a desktop.

## Concurrent connections

`hertz-loadgen connections` (`connections-20261202-023612`): 110,000 keep-alive connections opened
from five loopback source addresses (127.0.0.1-5, about 28k ephemeral ports each) at 10,000 per
second, held for 60 s, each sending a request every 20 s and checking for a 2xx response.
Load balancer: io_uring engine, 2 workers, under a 3 GiB memory cap.

| Metric | Value |
|---|---|
| Connections open at the same time (peak) | **110,000** |
| Connect errors | 0 |
| Requests served | 325,929 |
| Failed requests / dropped connections | 0 / 0 |
| Load balancer warnings logged | 0 |
| Load balancer RSS at peak | 809 MiB (about 7.4 KiB per connection, from 17 MiB idle) |

### What the 110k test found and how it was fixed

The first full run held all 110,000 connections but 9,273 requests failed in one burst as the count
peaked. Classifying the failures in the load generator showed all of them were `502` responses
(no resets, no I/O errors), and the load balancer's log showed `backend connect timed out`. Under a
burst of concurrent requests the proxy opened thousands of new backend connections at once, the
backend's accept queue overflowed, its SYNs were dropped, and connects hit the 1 s timeout.

The fix (`src/uring/pool.rs`, `BackendLimiter`): each worker caps open connections per backend
(`max_upstream_per_backend`, default 256, idle plus in use). Requests beyond the cap wait for a
connection to be returned rather than opening more. The test backend's listen backlog was also
raised. The rerun above had zero failures.

Two measurement pitfalls also showed up and are handled in the script: binding a source address
before `connect()` makes the kernel search for a port that is free for every destination, which
slows down sharply as ports fill (fixed with `IP_BIND_ADDRESS_NO_PORT`), and back-to-back runs leave
up to 65,536 sockets in `TIME_WAIT` that collide with the next run's ports (wait for them to drain).
