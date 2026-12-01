//! Load generator for Hertz-L7LB benchmarks.
//!
//! Latency at a fixed request rate (open loop, coordinated-omission corrected):
//!   hertz-loadgen latency --target 127.0.0.1:3000 --rate 20000 --connections 64 --duration 30
//!                         [--warmup 5] [--path /] [--threads 4]
//!
//! Hold many concurrent connections, each sending a request every `--interval` seconds:
//!   hertz-loadgen connections --target 127.0.0.1:3000 --count 100000
//!                         --source-ips 127.0.0.1,127.0.0.2,127.0.0.3,127.0.0.4
//!                         [--ramp 10000] [--hold 60] [--interval 15] [--lb-pid PID] [--threads 4]
//!
//! Latency mode: each connection sends at `rate / connections` per second on a fixed schedule.
//! When a connection is still busy with the previous response at a request's scheduled time,
//! latency is measured from the scheduled time (the server's delay counts, as in wrk2). When it
//! is idle, latency is measured from the actual send, so the generator's own timer jitter is not
//! blamed on the server.

use std::collections::HashMap;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use hdrhistogram::Histogram;
use hertz_l7lb::http1;
use hertz_l7lb::http1::BodyFraming;
use hertz_l7lb::http1::ChunkedTracker;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpSocket;
use tokio::net::TcpStream;
use tokio::time::Instant;

fn main() {
    let mut argv = std::env::args().skip(1);
    let mode = argv.next().unwrap_or_default();
    let args = parse_args(argv);
    let threads: usize = arg(&args, "threads", 4);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .expect("failed to build runtime");
    match mode.as_str() {
        "latency" => runtime.block_on(latency(&args)),
        "connections" => runtime.block_on(connections(&args)),
        _ => {
            eprintln!("usage: hertz-loadgen <latency|connections> [options] (see source header)");
            std::process::exit(2);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Latency mode

async fn latency(args: &HashMap<String, String>) {
    let target: SocketAddr = arg_str(args, "target", "127.0.0.1:3000")
        .parse()
        .expect("--target must be ADDR:PORT");
    let rate: f64 = arg(args, "rate", 10_000.0);
    let conns: usize = arg(args, "connections", 64);
    let duration = Duration::from_secs_f64(arg(args, "duration", 30.0));
    let warmup = Duration::from_secs_f64(arg(args, "warmup", 5.0));
    let path = arg_str(args, "path", "/").to_string();
    let request =
        Arc::new(format!("GET {path} HTTP/1.1\r\nHost: hertz-bench\r\n\r\n").into_bytes());

    let start = Instant::now() + Duration::from_millis(200);
    let measure_from = start + warmup;
    let end = measure_from + duration;
    let interval = Duration::from_secs_f64(conns as f64 / rate);

    let mut tasks = Vec::with_capacity(conns);
    for i in 0..conns {
        let request = Arc::clone(&request);
        // Stagger connections across one interval so sends are spread evenly in time.
        let first = start + interval.mul_f64(i as f64 / conns as f64);
        tasks.push(tokio::spawn(async move {
            let mut hist = Histogram::<u64>::new_with_bounds(1, 60_000_000, 3)
                .expect("valid histogram bounds");
            let mut stats = ConnStats::default();
            let Ok(mut stream) = TcpStream::connect(target).await else {
                stats.errors += 1;
                return (hist, stats);
            };
            let _ = stream.set_nodelay(true);
            let mut buf = Vec::with_capacity(4096);
            let mut scheduled = first;
            let mut previous_end = Instant::now();
            while scheduled < end {
                let busy = previous_end > scheduled;
                if !busy {
                    tokio::time::sleep_until(scheduled).await;
                }
                let sent = Instant::now();
                let ok = exchange(&mut stream, &request, &mut buf).await;
                let finished = Instant::now();
                if scheduled >= measure_from {
                    if ok {
                        let from = if busy { scheduled } else { sent };
                        let micros = finished.duration_since(from).as_micros().max(1) as u64;
                        hist.saturating_record(micros);
                        stats.ok += 1;
                    } else {
                        stats.errors += 1;
                    }
                }
                if !ok {
                    match TcpStream::connect(target).await {
                        Ok(s) => {
                            let _ = s.set_nodelay(true);
                            stream = s;
                            buf.clear();
                        }
                        Err(_) => break,
                    }
                }
                previous_end = finished;
                scheduled += interval;
            }
            (hist, stats)
        }));
    }

    let mut total =
        Histogram::<u64>::new_with_bounds(1, 60_000_000, 3).expect("valid histogram bounds");
    let mut stats = ConnStats::default();
    for task in tasks {
        let (hist, s) = task.await.expect("connection task panicked");
        total.add(&hist).expect("histograms share bounds");
        stats.ok += s.ok;
        stats.errors += s.errors;
    }
    let secs = duration.as_secs_f64();
    println!(
        "{{\"mode\":\"latency\",\"target_rps\":{rate},\"achieved_rps\":{:.0},\"connections\":{conns},\
         \"requests\":{},\"errors\":{},\"p50_us\":{},\"p90_us\":{},\"p99_us\":{},\"p99_9_us\":{},\
         \"p99_99_us\":{},\"max_us\":{},\"mean_us\":{:.1}}}",
        stats.ok as f64 / secs,
        stats.ok,
        stats.errors,
        total.value_at_quantile(0.50),
        total.value_at_quantile(0.90),
        total.value_at_quantile(0.99),
        total.value_at_quantile(0.999),
        total.value_at_quantile(0.9999),
        total.max(),
        total.mean(),
    );
}

#[derive(Default)]
struct ConnStats {
    ok: u64,
    errors: u64,
}

/// Sends one request and reads one complete 2xx response. False on any error.
async fn exchange(stream: &mut TcpStream, request: &[u8], buf: &mut Vec<u8>) -> bool {
    if stream.write_all(request).await.is_err() {
        return false;
    }
    read_response(stream, buf).await
}

async fn read_response(stream: &mut TcpStream, buf: &mut Vec<u8>) -> bool {
    let mut chunk = [0u8; 8192];
    let head = loop {
        match http1::parse_response(buf, false) {
            Ok(Some(head)) => break head,
            Ok(None) => {}
            Err(_) => return false,
        }
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return false,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let mut consumed = head.head_len;
    match head.framing {
        BodyFraming::Length(n) => {
            while buf.len() - consumed < n as usize {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return false,
                    Ok(r) => buf.extend_from_slice(&chunk[..r]),
                }
            }
            consumed += n as usize;
        }
        BodyFraming::Chunked => {
            let mut tracker = ChunkedTracker::new();
            loop {
                let Ok(n) = tracker.feed(&buf[consumed..]) else {
                    return false;
                };
                consumed += n;
                if tracker.is_done() {
                    break;
                }
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => return false,
                    Ok(r) => buf.extend_from_slice(&chunk[..r]),
                }
            }
        }
        BodyFraming::Empty => {}
        BodyFraming::UntilClose => return false,
    }
    buf.drain(..consumed);
    (200..300).contains(&head.status)
}

// ---------------------------------------------------------------------------------------------
// Connections mode

#[derive(Default)]
struct Counters {
    open: AtomicU64,
    connect_errors: AtomicU64,
    requests_ok: AtomicU64,
    requests_failed: AtomicU64,
    dropped: AtomicU64,
    /// Failure breakdown: non-2xx response, peer closed, other I/O error.
    failed_status: AtomicU64,
    failed_closed: AtomicU64,
    failed_io: AtomicU64,
}

async fn connections(args: &HashMap<String, String>) {
    let target: SocketAddr = arg_str(args, "target", "127.0.0.1:3000")
        .parse()
        .expect("--target must be ADDR:PORT");
    let count: u64 = arg(args, "count", 100_000);
    let ramp: u64 = arg(args, "ramp", 10_000);
    let hold = Duration::from_secs_f64(arg(args, "hold", 60.0));
    let interval = Duration::from_secs_f64(arg(args, "interval", 15.0));
    let lb_pid: Option<u32> = args
        .get("lb-pid")
        .map(|p| p.parse().expect("--lb-pid must be a number"));
    let sources: Vec<IpAddr> = arg_str(args, "source-ips", "127.0.0.1")
        .split(',')
        .map(|ip| {
            ip.trim()
                .parse()
                .expect("--source-ips must be comma-separated IPs")
        })
        .collect();
    let request = Arc::new(b"GET / HTTP/1.1\r\nHost: hertz-bench\r\n\r\n".to_vec());
    let counters = Arc::new(Counters::default());
    let connect_slots = Arc::new(tokio::sync::Semaphore::new(2_000));

    let started = Instant::now();
    let release = started + Duration::from_secs_f64(count as f64 / ramp as f64) + hold;
    let reporter = tokio::spawn(report_progress(Arc::clone(&counters), lb_pid, count));

    let batch = (ramp / 100).max(1);
    let mut tick = tokio::time::interval(Duration::from_millis(10));
    let mut launched: u64 = 0;
    while launched < count {
        tick.tick().await;
        for _ in 0..batch.min(count - launched) {
            let source = sources[(launched as usize) % sources.len()];
            let phase = interval.mul_f64((launched % 1000) as f64 / 1000.0);
            tokio::spawn(hold_connection(
                target,
                source,
                Arc::clone(&request),
                Arc::clone(&counters),
                Arc::clone(&connect_slots),
                interval,
                phase,
                release,
            ));
            launched += 1;
        }
    }
    tokio::time::sleep_until(release + Duration::from_secs(2)).await;
    reporter.abort();
    let c = &counters;
    println!(
        "{{\"mode\":\"connections\",\"requested\":{count},\"peak_open\":{},\"connect_errors\":{},\
         \"requests_ok\":{},\"requests_failed\":{},\"dropped\":{},\"failed_status\":{},\"first_bad_status\":{},\
         \"failed_closed\":{},\"failed_io\":{},\"elapsed_s\":{:.1}}}",
        PEAK.load(Ordering::Relaxed),
        c.connect_errors.load(Ordering::Relaxed),
        c.requests_ok.load(Ordering::Relaxed),
        c.requests_failed.load(Ordering::Relaxed),
        c.dropped.load(Ordering::Relaxed),
        c.failed_status.load(Ordering::Relaxed),
        FIRST_BAD_STATUS.load(Ordering::Relaxed),
        c.failed_closed.load(Ordering::Relaxed),
        c.failed_io.load(Ordering::Relaxed),
        started.elapsed().as_secs_f64(),
    );
}

static PEAK: AtomicU64 = AtomicU64::new(0);
static FIRST_BAD_STATUS: AtomicU64 = AtomicU64::new(0);

enum Outcome {
    Ok,
    Status(u16),
    Closed,
    Io,
}

/// Like `exchange`, but says why a request failed.
async fn exchange_detailed(stream: &mut TcpStream, request: &[u8], buf: &mut Vec<u8>) -> Outcome {
    if stream.write_all(request).await.is_err() {
        return Outcome::Io;
    }
    let mut chunk = [0u8; 4096];
    let head = loop {
        match http1::parse_response(buf, false) {
            Ok(Some(head)) => break head,
            Ok(None) => {}
            Err(_) => return Outcome::Io,
        }
        match stream.read(&mut chunk).await {
            Ok(0) => return Outcome::Closed,
            Err(_) => return Outcome::Io,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let BodyFraming::Length(n) = head.framing else {
        buf.clear();
        return if (200..300).contains(&head.status) {
            Outcome::Ok
        } else {
            Outcome::Status(head.status)
        };
    };
    while buf.len() - head.head_len < n as usize {
        match stream.read(&mut chunk).await {
            Ok(0) => return Outcome::Closed,
            Err(_) => return Outcome::Io,
            Ok(r) => buf.extend_from_slice(&chunk[..r]),
        }
    }
    buf.drain(..head.head_len + n as usize);
    if (200..300).contains(&head.status) {
        Outcome::Ok
    } else {
        Outcome::Status(head.status)
    }
}

#[allow(clippy::too_many_arguments)]
async fn hold_connection(
    target: SocketAddr,
    source: IpAddr,
    request: Arc<Vec<u8>>,
    counters: Arc<Counters>,
    connect_slots: Arc<tokio::sync::Semaphore>,
    interval: Duration,
    phase: Duration,
    release: Instant,
) {
    let stream = {
        let _slot = connect_slots
            .acquire()
            .await
            .expect("semaphore is never closed");
        match connect_from(source, target).await {
            Ok(stream) => stream,
            Err(_) => {
                counters.connect_errors.fetch_add(1, Ordering::Relaxed);
                return;
            }
        }
    };
    let mut stream = stream;
    let open = counters.open.fetch_add(1, Ordering::Relaxed) + 1;
    PEAK.fetch_max(open, Ordering::Relaxed);
    let mut buf = Vec::with_capacity(512);
    let mut next = Instant::now() + phase;
    let mut alive = true;
    while next < release {
        tokio::time::sleep_until(next).await;
        match exchange_detailed(&mut stream, &request, &mut buf).await {
            Outcome::Ok => {
                counters.requests_ok.fetch_add(1, Ordering::Relaxed);
            }
            failure => {
                counters.requests_failed.fetch_add(1, Ordering::Relaxed);
                let bucket = match failure {
                    Outcome::Status(_) => &counters.failed_status,
                    Outcome::Closed => &counters.failed_closed,
                    _ => &counters.failed_io,
                };
                bucket.fetch_add(1, Ordering::Relaxed);
                if let Outcome::Status(code) = failure {
                    if FIRST_BAD_STATUS.load(Ordering::Relaxed) == 0 {
                        FIRST_BAD_STATUS.store(u64::from(code), Ordering::Relaxed);
                    }
                }
                alive = false;
                break;
            }
        }
        next += interval;
    }
    if alive {
        tokio::time::sleep_until(release).await;
    } else {
        counters.dropped.fetch_add(1, Ordering::Relaxed);
    }
    counters.open.fetch_sub(1, Ordering::Relaxed);
}

async fn connect_from(source: IpAddr, target: SocketAddr) -> std::io::Result<TcpStream> {
    let socket = match source {
        IpAddr::V4(_) => TcpSocket::new_v4()?,
        IpAddr::V6(_) => TcpSocket::new_v6()?,
    };
    // Defer the source-port choice to connect(): the kernel then only needs the 4-tuple to be
    // unique, instead of searching for a port that is free for every destination at bind time
    // (which gets slow and runs out as tens of thousands of ports fill up).
    #[cfg(target_os = "linux")]
    nix::sys::socket::setsockopt(
        &socket,
        nix::sys::socket::sockopt::IpBindAddressNoPort,
        &true,
    )?;
    socket.bind(SocketAddr::new(source, 0))?;
    let stream = socket.connect(target).await?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

async fn report_progress(counters: Arc<Counters>, lb_pid: Option<u32>, count: u64) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tick.tick().await;
        let rss = lb_pid
            .and_then(rss_mib)
            .map(|m| format!(" lb_rss={m:.0}MiB"))
            .unwrap_or_default();
        eprintln!(
            "open={}/{count} connect_errors={} ok={} failed={}{rss}",
            counters.open.load(Ordering::Relaxed),
            counters.connect_errors.load(Ordering::Relaxed),
            counters.requests_ok.load(Ordering::Relaxed),
            counters.requests_failed.load(Ordering::Relaxed),
        );
    }
}

/// Resident set size of a process in MiB, from /proc (Linux).
fn rss_mib(pid: u32) -> Option<f64> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kib: f64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024.0)
}

// ---------------------------------------------------------------------------------------------
// Arguments

fn parse_args(argv: impl Iterator<Item = String>) -> HashMap<String, String> {
    let mut args = HashMap::new();
    let mut it = argv;
    while let Some(key) = it.next() {
        let key = key
            .strip_prefix("--")
            .unwrap_or_else(|| panic!("unexpected argument {key}"))
            .to_string();
        let value = it.next().unwrap_or_else(|| panic!("--{key} needs a value"));
        args.insert(key, value);
    }
    args
}

fn arg<T: std::str::FromStr>(args: &HashMap<String, String>, key: &str, default: T) -> T {
    args.get(key)
        .map(|v| {
            v.parse()
                .unwrap_or_else(|_| panic!("invalid value for --{key}"))
        })
        .unwrap_or(default)
}

fn arg_str<'a>(args: &'a HashMap<String, String>, key: &str, default: &'a str) -> &'a str {
    args.get(key).map(String::as_str).unwrap_or(default)
}
