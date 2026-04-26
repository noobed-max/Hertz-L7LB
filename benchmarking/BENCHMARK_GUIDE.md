# 🏁 Hertz-L7LB Benchmark Guide

Complete guide to run benchmarks from a **clean slate**. Follow steps in order.

---

## Step 0: Prerequisites

Make sure these are installed:

| Tool | Check | Install |
|---|---|---|
| Docker + Compose | `docker --version` | [docs.docker.com](https://docs.docker.com/get-docker/) |
| wrk | `wrk --version` | `./scripts/install_tools.sh` |
| hey | `hey --version` | `./scripts/install_tools.sh` |
| vegeta | `vegeta --version` | `./scripts/install_tools.sh` |
| Rust | `cargo --version` | [rustup.rs](https://rustup.rs/) |

```bash
# Install missing benchmark tools:
cd benchmarking/
./scripts/install_tools.sh
```

---

## Step 1: Kill Everything

```bash
# Kill any running load balancers or benchmark tools
sudo pkill -f hertz-l7lb 2>/dev/null; true
sudo pkill -f wrk 2>/dev/null; true
sudo pkill -f hey 2>/dev/null; true
sudo pkill -f vegeta 2>/dev/null; true
```

---

## Step 2: Docker — Stop, Remove, Prune

```bash
cd benchmarking/

# Stop ALL benchmark containers (backends, BFE, Pingora)
docker compose down --remove-orphans -v 2>/dev/null; true

# Remove all stopped containers
docker container prune -f

# Remove dangling images (not tagged)
docker image prune -f
```

**Optional — reclaim more disk space:**

```bash
# Remove ALL unused images (bigger cleanup)
docker image prune -a -f

# Full nuclear — removes everything including volumes
docker system prune -a --volumes -f
```

---

## Step 3: Clean Old Results & Build Artifacts

```bash
# Delete all previous benchmark results
rm -rf benchmarking/results/*/

# Delete compiled Hertz binary (forces clean rebuild)
rm -f Hertz-L7LB/target/release/hertz-l7lb
```

**Optional — full clean rebuild (~2 min longer):**

```bash
cd Hertz-L7LB && cargo clean
```

---

## Step 4: Setup External Storage (Optional)

If you want to store Docker volumes and build cache on an external drive:

```bash
cd benchmarking/
./scripts/setup_storage.sh --path /your/external/drive/path
```

> ⚠️ **If your drive uses NTFS**: When asked **"Redirect Docker data-root?"** → Press **N**
>
> Docker requires a Linux-native filesystem (ext4) for its `data-root`. NTFS does
> not support Linux overlayfs. Only volumes and build cache paths are safe to store on NTFS.

---

## Step 5: Raise File Descriptor Limit ⚠️

**This is critical.** Without it you'll get `Too many open files (os error 24)`.

```bash
ulimit -n 65536
```

Verify:
```bash
ulimit -n
# Should print 65536 (or at least > 4096)
```

> **Note:** The benchmark script (`run_benchmarks.sh`) attempts to do this automatically,
> but if your shell has a hard limit below 65536, set it manually first.

To make permanent, add to `~/.bashrc`:
```bash
echo "ulimit -n 65536" >> ~/.bashrc
```

---

## Step 6: Build Everything

```bash
cd benchmarking/
./scripts/build_all.sh
```

This will:
- `cargo build --release` for Hertz-L7LB
- Pull/verify BFE Docker image
- Build/verify Pingora Docker image

---

## Step 7: Run Benchmarks

```bash
cd benchmarking/
./scripts/run_benchmarks.sh
```

Takes ~15 minutes. Tests all 3 LBs × 8 tests each.

**To benchmark only one LB:**
```bash
./scripts/run_benchmarks.sh hertz
./scripts/run_benchmarks.sh pingora
./scripts/run_benchmarks.sh bfe
```

---

## 🚀 Quick Copy-Paste (Full Reset + Run)

Copy this entire block into your terminal from the repository root:

```bash
sudo pkill -f hertz-l7lb 2>/dev/null; true
sudo pkill -f wrk 2>/dev/null; true
sudo pkill -f hey 2>/dev/null; true
sudo pkill -f vegeta 2>/dev/null; true
cd benchmarking/
docker compose down --remove-orphans -v 2>/dev/null; true
docker container prune -f
docker image prune -f
rm -rf results/*/
rm -f ../Hertz-L7LB/target/release/hertz-l7lb
ulimit -n 65536
./scripts/build_all.sh
./scripts/run_benchmarks.sh
```

---

## 🔧 Troubleshooting

### `Too many open files (os error 24)`

The process hit the file descriptor limit. Each TCP connection = 1 FD.

```bash
# Fix: raise the limit
ulimit -n 65536

# Check current limit:
ulimit -n

# If you can't raise above 4096, edit system limits:
sudo bash -c 'echo "* soft nofile 65536" >> /etc/security/limits.conf'
sudo bash -c 'echo "* hard nofile 65536" >> /etc/security/limits.conf'
# Then logout and login again
```

### `No healthy backends available`

Backend Nginx containers aren't running or unreachable.

```bash
# Check if backends are running:
docker ps | grep bench-backend

# If not running, start them:
cd benchmarking/
docker compose up -d backend-1 backend-2 backend-3

# Test backends directly:
curl http://127.0.0.1:8081/
curl http://127.0.0.1:8082/
curl http://127.0.0.1:8083/
```

### `address already in use` (port 3000)

Previous Hertz instance still running.

```bash
sudo pkill -f hertz-l7lb
sleep 2
# Or find and kill by port:
sudo lsof -ti :3000 | xargs kill -9
```

### Pingora build fails

```bash
# Check the build log (generated during build_all.sh):
tail -20 benchmarking/pingora_build.log

# Pingora needs lots of RAM to compile. Close other apps.
# You can also skip Pingora and benchmark only Hertz vs BFE:
./scripts/run_benchmarks.sh hertz
./scripts/run_benchmarks.sh bfe
```

### BFE shows non-2xx responses

This is a known BFE routing configuration behavior — BFE returns 404 for routes it doesn't
match. Its throughput numbers are still valid for raw proxy overhead comparison.

### Docker `no space left on device`

```bash
# Nuclear cleanup:
docker system prune -a --volumes -f
```

To check available space:
```bash
df -h /var/lib/docker   # or wherever your Docker data-root is
```

### Benchmark results look wrong (0 RPS)

```bash
# 1. Make sure ulimit is set:
ulimit -n 65536

# 2. Test Hertz manually first (from repository root):
./Hertz-L7LB/target/release/hertz-l7lb ./benchmarking/configs/hertz/config.toml &
sleep 2
curl http://127.0.0.1:3000/
wrk -t2 -c10 -d5s http://127.0.0.1:3000/
pkill -f hertz-l7lb
```

---

*Hertz-L7LB Benchmarking Suite*
