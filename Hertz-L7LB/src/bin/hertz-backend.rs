//! Minimal, fast HTTP/1.1 backend for benchmarks and end-to-end tests.
//!
//! `hertz-backend [--listen ADDR] [--id NAME] [--body-size N] [--threads N]`
//!
//! Prints `listening on <addr>` once bound. Every response echoes what the proxy sent, so tests
//! can assert on it: `X-Backend-Id`, `X-Body-Length` (request payload bytes received, after chunk decoding),
//! `X-Seen-Traceparent` and `X-Seen-Forwarded-For`. Paths: `/chunked` answers with a chunked
//! body, `/slow?ms=N` waits N ms first; anything else returns `--body-size` bytes.

use std::collections::HashMap;
use std::io::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use hertz_l7lb::http1;
use hertz_l7lb::http1::BodyFraming;
use hertz_l7lb::http1::ChunkedTracker;
use tokio::io::AsyncReadExt;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio::net::TcpSocket;
use tokio::net::TcpStream;

struct Settings {
    id: String,
    body: Vec<u8>,
}

fn main() {
    let args = parse_args();
    let listen: SocketAddr = args
        .get("listen")
        .map(String::as_str)
        .unwrap_or("127.0.0.1:8081")
        .parse()
        .expect("--listen must be ADDR:PORT");
    let threads: usize = args
        .get("threads")
        .map(|t| t.parse().expect("--threads must be a number"))
        .unwrap_or(2);
    let body_size: usize = args
        .get("body-size")
        .map(|b| b.parse().expect("--body-size must be a number"))
        .unwrap_or(2);
    let settings = Arc::new(Settings {
        id: args
            .get("id")
            .cloned()
            .unwrap_or_else(|| "backend".to_string()),
        body: vec![b'x'; body_size],
    });
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .expect("failed to build runtime");
    runtime.block_on(async move {
        let socket = if listen.is_ipv4() {
            TcpSocket::new_v4()
        } else {
            TcpSocket::new_v6()
        }
        .expect("failed to create socket");
        socket
            .set_reuseaddr(true)
            .expect("failed to set SO_REUSEADDR");
        socket
            .bind(listen)
            .expect("failed to bind --listen address");
        // A deep accept queue so connection bursts from the proxy are not dropped.
        let listener: TcpListener = socket.listen(16_384).expect("failed to listen");
        let local = listener
            .local_addr()
            .expect("bound listener has an address");
        println!("listening on {local}");
        std::io::stdout().flush().expect("stdout is writable");
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                continue;
            };
            let _ = stream.set_nodelay(true);
            tokio::spawn(serve(stream, Arc::clone(&settings)));
        }
    });
}

async fn serve(mut stream: TcpStream, settings: Arc<Settings>) {
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut out: Vec<u8> = Vec::with_capacity(4096 + settings.body.len());
    loop {
        // Read a full request head.
        let head = loop {
            match http1::parse_request(&buf) {
                Ok(Some(head)) => break head,
                Ok(None) => {}
                Err(_) => return,
            }
            if !read_some(&mut stream, &mut buf).await {
                return;
            }
        };
        let header = |name: &str| -> Option<String> {
            head.headers
                .iter()
                .find(|h| buf[h.name.clone()].eq_ignore_ascii_case(name.as_bytes()))
                .map(|h| String::from_utf8_lossy(&buf[h.value.clone()]).into_owned())
        };
        let target = String::from_utf8_lossy(&buf[head.target.clone()]).into_owned();
        let traceparent = header("traceparent");
        let forwarded_for = header("x-forwarded-for");
        let keep_alive = head.keep_alive;

        // Consume the request body.
        let mut consumed = head.head_len;
        let mut body_len: u64 = 0;
        match head.framing {
            BodyFraming::Length(n) => {
                while (buf.len() - consumed) < n as usize {
                    if !read_some(&mut stream, &mut buf).await {
                        return;
                    }
                }
                body_len = n;
                consumed += n as usize;
            }
            BodyFraming::Chunked => {
                let mut tracker = ChunkedTracker::new();
                loop {
                    let Ok(n) = tracker.feed(&buf[consumed..]) else {
                        return;
                    };
                    consumed += n;
                    if tracker.is_done() {
                        body_len = tracker.data_len();
                        break;
                    }
                    if !read_some(&mut stream, &mut buf).await {
                        return;
                    }
                }
            }
            BodyFraming::Empty | BodyFraming::UntilClose => {}
        }
        buf.drain(..consumed);

        if let Some(ms) = target
            .strip_prefix("/slow?ms=")
            .and_then(|v| v.parse::<u64>().ok())
        {
            tokio::time::sleep(Duration::from_millis(ms)).await;
        }

        out.clear();
        out.extend_from_slice(b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\n");
        let _ = write!(
            out,
            "X-Backend-Id: {}\r\nX-Body-Length: {body_len}\r\n",
            settings.id
        );
        if let Some(value) = &traceparent {
            let _ = write!(out, "X-Seen-Traceparent: {value}\r\n");
        }
        if let Some(value) = &forwarded_for {
            let _ = write!(out, "X-Seen-Forwarded-For: {value}\r\n");
        }
        if !keep_alive {
            out.extend_from_slice(b"Connection: close\r\n");
        }
        if target == "/chunked" {
            out.extend_from_slice(
                b"Transfer-Encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n",
            );
        } else {
            let _ = write!(out, "Content-Length: {}\r\n\r\n", settings.body.len());
            out.extend_from_slice(&settings.body);
        }
        if stream.write_all(&out).await.is_err() || !keep_alive {
            return;
        }
    }
}

/// Appends whatever is available to `buf`; false on EOF or error.
async fn read_some(stream: &mut TcpStream, buf: &mut Vec<u8>) -> bool {
    let mut chunk = [0u8; 16 * 1024];
    match stream.read(&mut chunk).await {
        Ok(0) | Err(_) => false,
        Ok(n) => {
            buf.extend_from_slice(&chunk[..n]);
            true
        }
    }
}

fn parse_args() -> HashMap<String, String> {
    let mut args = HashMap::new();
    let mut it = std::env::args().skip(1);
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
