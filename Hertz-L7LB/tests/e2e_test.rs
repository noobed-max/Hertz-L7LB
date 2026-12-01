//! End-to-end tests: the real `hertz-l7lb` binary in front of real `hertz-backend` processes,
//! driven over raw TCP. Each test runs against both engines.

use std::io::BufRead;
use std::io::BufReader;
use std::io::Read;
use std::io::Write;
use std::net::SocketAddr;
use std::net::TcpListener;
use std::net::TcpStream;
use std::path::PathBuf;
use std::process::Child;
use std::process::Command;
use std::process::Stdio;
use std::thread;
use std::time::Duration;
use std::time::Instant;

use hertz_l7lb::http1;
use hertz_l7lb::http1::BodyFraming;
use hertz_l7lb::http1::ChunkedTracker;

const ENGINES: [&str; 2] = ["io_uring", "epoll"];

/// A child process that is killed when the test ends (pass or fail).
struct Proc(Child);

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start_backend(id: &str) -> (Proc, SocketAddr) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_hertz-backend"))
        .args(["--listen", "127.0.0.1:0", "--id", id, "--threads", "1"])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn hertz-backend");
    let stdout = child.stdout.take().expect("piped stdout");
    let mut line = String::new();
    BufReader::new(stdout)
        .read_line(&mut line)
        .expect("backend prints its address");
    let addr = line
        .trim()
        .strip_prefix("listening on ")
        .expect("backend banner")
        .parse()
        .expect("backend address");
    (Proc(child), addr)
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .expect("bind ephemeral port")
        .local_addr()
        .expect("local addr")
        .port()
}

struct Lb {
    _proc: Proc,
    addr: SocketAddr,
    config_path: PathBuf,
    dir: PathBuf,
}

impl Drop for Lb {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn config_text(port: u16, engine: &str, backend: SocketAddr, otel: bool) -> String {
    let telemetry = if otel {
        "[telemetry]\notel_enabled = true\notel_endpoint = \"http://127.0.0.1:1\"\nprometheus_enabled = false\nsample_rate = 1.0\n"
    } else {
        "[telemetry]\nprometheus_enabled = false\n"
    };
    format!(
        "[server]\nlisten_addr = \"127.0.0.1:{port}\"\nworkers = 2\nengine = \"{engine}\"\n\
         upstream_timeout_ms = 2000\n\
         [[routes]]\nname = \"default\"\npath_prefix = \"/\"\n[[routes.backends]]\naddr = \"{backend}\"\n\
         [health_check]\ninterval_secs = 60\n{telemetry}"
    )
}

fn start_lb(test: &str, engine: &str, backend: SocketAddr, otel: bool) -> Lb {
    let dir =
        std::env::temp_dir().join(format!("hertz-e2e-{test}-{engine}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("create temp dir");
    let config_path = dir.join("config.toml");
    let port = free_port();
    std::fs::write(&config_path, config_text(port, engine, backend, otel)).expect("write config");
    let child = Command::new(env!("CARGO_BIN_EXE_hertz-l7lb"))
        .arg(&config_path)
        .env("RUST_LOG", if otel { "info" } else { "warn" })
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn hertz-l7lb");
    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let deadline = Instant::now() + Duration::from_secs(10);
    while TcpStream::connect(addr).is_err() {
        assert!(
            Instant::now() < deadline,
            "load balancer did not start listening"
        );
        thread::sleep(Duration::from_millis(20));
    }
    Lb {
        _proc: Proc(child),
        addr,
        config_path,
        dir,
    }
}

/// A parsed response: status, headers (lower-cased names) and body.
struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Reads one response; `pending` carries bytes already read past previous responses.
fn read_response(stream: &mut TcpStream, pending: &mut Vec<u8>) -> Response {
    let mut chunk = [0u8; 16 * 1024];
    let mut fill = |stream: &mut TcpStream, pending: &mut Vec<u8>| {
        let n = stream.read(&mut chunk).expect("read from load balancer");
        assert!(n > 0, "connection closed before the response was complete");
        pending.extend_from_slice(&chunk[..n]);
    };
    let head = loop {
        if let Some(head) = http1::parse_response(pending, false).expect("valid response head") {
            break head;
        }
        fill(stream, pending);
    };
    let mut fields = [httparse::EMPTY_HEADER; 64];
    let mut parsed = httparse::Response::new(&mut fields);
    parsed
        .parse(&pending[..head.head_len])
        .expect("reparse head");
    let headers = parsed
        .headers
        .iter()
        .map(|h| {
            (
                h.name.to_ascii_lowercase(),
                String::from_utf8_lossy(h.value).into_owned(),
            )
        })
        .collect();
    let mut offset = head.head_len;
    let body = match head.framing {
        BodyFraming::Length(n) => {
            while pending.len() - offset < n as usize {
                fill(stream, pending);
            }
            offset += n as usize;
            pending[head.head_len..offset].to_vec()
        }
        BodyFraming::Chunked => {
            let mut tracker = ChunkedTracker::new();
            loop {
                offset += tracker
                    .feed(&pending[offset..])
                    .expect("valid chunked body");
                if tracker.is_done() {
                    break;
                }
                fill(stream, pending);
            }
            pending[head.head_len..offset].to_vec()
        }
        BodyFraming::Empty => Vec::new(),
        BodyFraming::UntilClose => {
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).expect("read until close");
            pending.extend_from_slice(&rest);
            offset = pending.len();
            pending[head.head_len..].to_vec()
        }
    };
    pending.drain(..offset);
    Response {
        status: head.status,
        headers,
        body,
    }
}

fn connect(lb: &Lb) -> TcpStream {
    let stream = TcpStream::connect(lb.addr).expect("connect to load balancer");
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .expect("set read timeout");
    stream
}

fn get(stream: &mut TcpStream, pending: &mut Vec<u8>, path: &str, extra: &str) -> Response {
    let request = format!("GET {path} HTTP/1.1\r\nHost: test\r\n{extra}\r\n");
    stream.write_all(request.as_bytes()).expect("send request");
    read_response(stream, pending)
}

#[test]
fn keep_alive_requests_and_forwarded_for() {
    for engine in ENGINES {
        let (_backend, backend_addr) = start_backend("A");
        let lb = start_lb("keepalive", engine, backend_addr, false);
        let mut stream = connect(&lb);
        let mut pending = Vec::new();
        for _ in 0..5 {
            let response = get(&mut stream, &mut pending, "/", "");
            assert_eq!(response.status, 200, "{engine}");
            assert_eq!(response.header("x-backend-id"), Some("A"), "{engine}");
            assert_eq!(
                response.header("x-seen-forwarded-for"),
                Some("127.0.0.1"),
                "{engine}"
            );
        }
    }
}

#[test]
fn request_bodies_are_streamed_to_the_backend() {
    for engine in ENGINES {
        let (_backend, backend_addr) = start_backend("A");
        let lb = start_lb("bodies", engine, backend_addr, false);
        let mut stream = connect(&lb);
        let mut pending = Vec::new();

        // Larger than every internal buffer, so the streaming path is exercised.
        let body = vec![b'z'; 300 * 1024];
        let head = format!(
            "POST /upload HTTP/1.1\r\nHost: test\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).expect("send head");
        stream.write_all(&body).expect("send body");
        let response = read_response(&mut stream, &mut pending);
        assert_eq!(response.status, 200, "{engine}");
        assert_eq!(response.header("x-body-length"), Some("307200"), "{engine}");

        let chunked = "POST /upload HTTP/1.1\r\nHost: test\r\nTransfer-Encoding: chunked\r\n\r\n\
                       5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n";
        stream
            .write_all(chunked.as_bytes())
            .expect("send chunked request");
        let response = read_response(&mut stream, &mut pending);
        assert_eq!(response.header("x-body-length"), Some("11"), "{engine}");
    }
}

#[test]
fn chunked_responses_are_relayed() {
    for engine in ENGINES {
        let (_backend, backend_addr) = start_backend("A");
        let lb = start_lb("chunked", engine, backend_addr, false);
        let mut stream = connect(&lb);
        let mut pending = Vec::new();
        let response = get(&mut stream, &mut pending, "/chunked", "");
        assert_eq!(response.status, 200, "{engine}");
        assert_eq!(
            response.body, b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
            "{engine}"
        );
        // The connection is still usable afterwards.
        assert_eq!(
            get(&mut stream, &mut pending, "/", "").status,
            200,
            "{engine}"
        );
    }
}

#[test]
fn pipelined_requests_are_answered_in_order() {
    for engine in ENGINES {
        let (_backend, backend_addr) = start_backend("A");
        let lb = start_lb("pipeline", engine, backend_addr, false);
        let mut stream = connect(&lb);
        let mut pending = Vec::new();
        stream
            .write_all(b"GET /chunked HTTP/1.1\r\nHost: t\r\n\r\nGET / HTTP/1.1\r\nHost: t\r\n\r\n")
            .expect("send pipelined requests");
        assert_eq!(
            read_response(&mut stream, &mut pending).body,
            b"5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n"
        );
        assert_eq!(
            read_response(&mut stream, &mut pending).body,
            b"xx",
            "{engine}"
        );
    }
}

#[test]
fn hot_reload_switches_backends_without_dropping_connections() {
    for engine in ENGINES {
        let (_a, addr_a) = start_backend("A");
        let (_b, addr_b) = start_backend("B");
        let lb = start_lb("reload", engine, addr_a, false);
        let mut long_lived = connect(&lb);
        let mut pending = Vec::new();
        assert_eq!(
            get(&mut long_lived, &mut pending, "/", "").header("x-backend-id"),
            Some("A")
        );

        let port = lb.addr.port();
        std::fs::write(&lb.config_path, config_text(port, engine, addr_b, false))
            .expect("rewrite config");

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut failures = 0;
        loop {
            // New connections and the connection opened before the reload must both keep working.
            let mut fresh = connect(&lb);
            let mut fresh_pending = Vec::new();
            let on_fresh = get(&mut fresh, &mut fresh_pending, "/", "");
            let on_old = get(&mut long_lived, &mut pending, "/", "");
            failures += usize::from(on_fresh.status != 200) + usize::from(on_old.status != 200);
            if on_fresh.header("x-backend-id") == Some("B")
                && on_old.header("x-backend-id") == Some("B")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "{engine}: reload never took effect"
            );
            thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(failures, 0, "{engine}: requests failed during the reload");
    }
}

#[test]
fn trace_context_is_propagated_to_the_backend() {
    const TRACE_ID: &str = "4bf92f3577b34da6a3ce929d0e0e4736";
    const CLIENT_SPAN: &str = "00f067aa0ba902b7";
    for engine in ENGINES {
        let (_backend, backend_addr) = start_backend("A");
        let lb = start_lb("trace", engine, backend_addr, true);
        let mut stream = connect(&lb);
        let mut pending = Vec::new();
        let header = format!("traceparent: 00-{TRACE_ID}-{CLIENT_SPAN}-01\r\n");
        let response = get(&mut stream, &mut pending, "/", &header);
        let seen = response
            .header("x-seen-traceparent")
            .expect("backend received a traceparent");
        let parts: Vec<&str> = seen.split('-').collect();
        assert_eq!(parts.len(), 4, "{engine}: {seen}");
        assert_eq!(parts[1], TRACE_ID, "{engine}: same trace");
        assert_ne!(
            parts[2], CLIENT_SPAN,
            "{engine}: parent is Hertz's span, not the client's"
        );
        assert_eq!(parts[3], "01", "{engine}: sampled flag preserved");
    }
}

#[test]
fn dead_backend_returns_bad_gateway() {
    for engine in ENGINES {
        let dead: SocketAddr = ([127, 0, 0, 1], free_port()).into();
        let lb = start_lb("dead", engine, dead, false);
        let mut stream = connect(&lb);
        let mut pending = Vec::new();
        let response = get(&mut stream, &mut pending, "/", "");
        assert_eq!(response.status, 502, "{engine}");
        assert_eq!(response.header("x-hertz-error"), Some("true"), "{engine}");
    }
}
