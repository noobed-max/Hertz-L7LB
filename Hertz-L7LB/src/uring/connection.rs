//! One client connection on the io_uring engine.
//!
//! # Zero-copy relay
//!
//! io_uring operations take ownership of their buffer and hand it back on completion. The relay
//! uses that directly: a buffer filled by a `read` on one socket is passed, unchanged, to a
//! `write` on the other socket. Request and response bodies, and response heads, are therefore
//! never copied in userspace. The only bytes the proxy serializes itself are the rewritten
//! request head (hop-by-hop headers removed, `X-Forwarded-For` and trace context added), which
//! is sent together with the body bytes already buffered in a single `writev`.

use std::cell::Cell;
use std::cell::RefCell;
use std::io;
use std::net::IpAddr;
use std::net::SocketAddr;
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use tokio_uring::net::TcpStream;
use tracing::debug;
use tracing::warn;

use crate::backend::Backend;
use crate::core::HeaderLookup;
use crate::core::RequestContext;
use crate::http1;
use crate::http1::BodyFraming;
use crate::http1::ChunkedTracker;
use crate::http1::HeadError;
use crate::http1::RequestHead;
use crate::http1::ResponseHead;
use crate::router::Route;
use crate::state::RuntimeState;
use crate::telemetry::propagation;
use crate::uring::pool;
use crate::uring::pool::BackendLimiter;
use crate::uring::pool::BufferPool;
use crate::uring::pool::Upstream;
use crate::uring::pool::UpstreamPool;
use crate::uring::SharedContext;

/// Initial client read buffer. Small on purpose: an idle keep-alive connection holds exactly one
/// of these (inside its pending read), which is what keeps 100k+ idle connections cheap. It grows
/// on demand for larger request heads and shrinks back afterwards.
const INITIAL_CLIENT_BUFFER: usize = 1024;
/// Relay buffer used while bytes are actively flowing; taken from and returned to a pool.
const RELAY_BUFFER: usize = 64 * 1024;
/// Buffer for the serialized upstream request head.
const HEAD_OUT_BUFFER: usize = 1024;
/// Consecutive server-side failures that open a backend's circuit breaker.
const BREAKER_THRESHOLD: u32 = 20;

/// State owned by one worker thread and shared by its connection tasks.
pub struct WorkerContext {
    worker_id: usize,
    shared: Arc<SharedContext>,
    upstreams: RefCell<UpstreamPool>,
    limiter: Rc<BackendLimiter>,
    relay_buffers: RefCell<BufferPool>,
    head_buffers: RefCell<BufferPool>,
    request_seq: Cell<u64>,
}

impl WorkerContext {
    pub fn new(worker_id: usize, shared: Arc<SharedContext>) -> Self {
        let upstreams = UpstreamPool::new(shared.max_idle_upstream, Duration::from_secs(30));
        let limiter = Rc::new(BackendLimiter::new(shared.max_upstream));
        Self {
            worker_id,
            shared,
            upstreams: RefCell::new(upstreams),
            limiter,
            relay_buffers: RefCell::new(BufferPool::new(RELAY_BUFFER, 256)),
            head_buffers: RefCell::new(BufferPool::new(HEAD_OUT_BUFFER, 256)),
            request_seq: Cell::new(0),
        }
    }

    fn next_request_id(&self) -> uuid::Uuid {
        let seq = self.request_seq.get() + 1;
        self.request_seq.set(seq);
        uuid::Uuid::from_u64_pair(self.worker_id as u64, seq)
    }
}

/// Serves HTTP/1.1 requests on one client connection until it closes.
pub async fn serve(client: TcpStream, peer: SocketAddr, ctx: Rc<WorkerContext>) {
    let mut buf = Vec::with_capacity(INITIAL_CLIENT_BUFFER);
    loop {
        let (head, filled) = match read_request_head(&client, buf, &ctx).await {
            Ok(parsed) => parsed,
            Err(HeadReadError::Closed) => return,
            Err(HeadReadError::Reject(status, reason)) => {
                let _ = client
                    .write_all(http1::simple_response(status, reason, reason, false))
                    .await;
                return;
            }
        };
        match proxy_request(&client, peer, filled, head, &ctx).await {
            Some(mut next) => {
                if next.capacity() > 4 * INITIAL_CLIENT_BUFFER
                    && next.len() <= INITIAL_CLIENT_BUFFER
                {
                    next.shrink_to(INITIAL_CLIENT_BUFFER);
                }
                buf = next;
            }
            None => return,
        }
    }
}

enum HeadReadError {
    /// The client closed (or idled out) between requests; nothing to send.
    Closed,
    /// Send this status, then close.
    Reject(u16, &'static str),
}

async fn read_request_head(
    client: &TcpStream,
    mut buf: Vec<u8>,
    ctx: &WorkerContext,
) -> Result<(RequestHead, Vec<u8>), HeadReadError> {
    loop {
        if !buf.is_empty() {
            match http1::parse_request(&buf) {
                Ok(Some(head)) => return Ok((head, buf)),
                Ok(None) => {}
                Err(HeadError::TooLarge | HeadError::TooManyHeaders) => {
                    return Err(HeadReadError::Reject(
                        431,
                        "Request Header Fields Too Large",
                    ));
                }
                Err(HeadError::Malformed | HeadError::AmbiguousFraming) => {
                    return Err(HeadReadError::Reject(400, "Bad Request"));
                }
            }
        }
        let between_requests = buf.is_empty();
        let wait = if between_requests {
            ctx.shared.timeouts.idle
        } else {
            ctx.shared.timeouts.header
        };
        match tokio::time::timeout(wait, read_more(client, buf)).await {
            Err(_) if between_requests => return Err(HeadReadError::Closed),
            Err(_) => return Err(HeadReadError::Reject(408, "Request Timeout")),
            Ok((Ok(0), _)) | Ok((Err(_), _)) => return Err(HeadReadError::Closed),
            Ok((Ok(_), filled)) => buf = filled,
        }
    }
}

/// Proxies one request. Returns the client buffer (holding any pipelined bytes) when the
/// connection should stay open, or `None` to close it.
async fn proxy_request(
    client: &TcpStream,
    peer: SocketAddr,
    mut buf: Vec<u8>,
    head: RequestHead,
    ctx: &WorkerContext,
) -> Option<Vec<u8>> {
    let start = Instant::now();
    let state = ctx.shared.state.load();
    let client_ip = peer.ip();
    // A proxy-generated reply may keep the connection open only if no request body is unread.
    let reply_keep_alive = head.keep_alive && head.framing == BodyFraming::Empty;

    if !state.rate_limiter.check(client_ip) {
        return reply(
            client,
            buf,
            &head,
            429,
            "Too Many Requests",
            "Rate limit exceeded. Retry later.",
            reply_keep_alive,
        )
        .await;
    }
    if head.upgrade {
        return reply(
            client,
            buf,
            &head,
            501,
            "Not Implemented",
            "Protocol upgrades are not supported.",
            false,
        )
        .await;
    }
    let (route, backend) = match select_backend(&state, &buf, &head, client_ip, ctx, start) {
        Ok(selected) => selected,
        Err(rejection) => {
            return reply(
                client,
                buf,
                &head,
                rejection.status,
                rejection.reason,
                rejection.message,
                reply_keep_alive,
            )
            .await;
        }
    };
    if !ctx.shared.breakers.allow_request(backend.id) {
        return reply(
            client,
            buf,
            &head,
            503,
            "Service Unavailable",
            "Backend circuit breaker is open.",
            reply_keep_alive,
        )
        .await;
    }

    // Everything that needs to borrow the request head happens before `buf` is moved into I/O.
    let method = text(&buf, head.method.clone());
    let is_head_request = method == "HEAD";
    let idempotent = matches!(
        method,
        "GET" | "HEAD" | "OPTIONS" | "TRACE" | "PUT" | "DELETE"
    );
    let expects_continue = ParsedHeaders {
        buf: &buf,
        head: &head,
    }
    .header("expect")
    .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"));
    let span = state.otel_enabled.then(|| {
        let headers = ParsedHeaders {
            buf: &buf,
            head: &head,
        };
        let incoming = propagation::IncomingTraceHeaders::collect(|name| headers.header(name));
        propagation::start_request_span(&incoming, method, text(&buf, head.target.clone()))
    });
    let outgoing = span
        .as_ref()
        .map(propagation::outgoing_headers)
        .unwrap_or_default();

    let body_start = head.head_len;
    let mut chunked: Option<ChunkedTracker> = None;
    let (body_end, body_complete) = match head.framing {
        BodyFraming::Empty | BodyFraming::UntilClose => (body_start, true),
        BodyFraming::Length(n) => {
            let take = ((buf.len() - body_start) as u64).min(n) as usize;
            (body_start + take, take as u64 == n)
        }
        BodyFraming::Chunked => {
            let mut tracker = ChunkedTracker::new();
            let Ok(consumed) = tracker.feed(&buf[body_start..]) else {
                return reply(
                    client,
                    buf,
                    &head,
                    400,
                    "Bad Request",
                    "Malformed chunked body.",
                    false,
                )
                .await;
            };
            let done = tracker.is_done();
            chunked = Some(tracker);
            (body_start + consumed, done)
        }
    };
    let body_remaining = match head.framing {
        BodyFraming::Length(n) => n - (body_end - body_start) as u64,
        _ => 0,
    };

    let mut head_out = ctx.head_buffers.borrow_mut().take();
    {
        let mut replace: Vec<&str> = Vec::new();
        if !outgoing.pairs.is_empty() {
            replace.extend(propagation::TRACE_HEADERS);
        }
        if expects_continue && !body_complete {
            replace.push("expect"); // Hertz answers 100-continue itself (below).
        }
        let extra: Vec<(&str, &str)> = outgoing
            .pairs
            .iter()
            .map(|(n, v)| (n.as_str(), v.as_str()))
            .collect();
        http1::write_upstream_head(&buf, &head, client_ip, &replace, &extra, &mut head_out);
    }

    let _connection_slot = backend.acquire();
    let replayable = body_complete && idempotent;
    let mut leftover: Option<Vec<u8>> = None;
    let mut attempt = 0;
    let (upstream, response, resp) = loop {
        let (upstream, reused) = match acquire_upstream(ctx, backend.addr, attempt > 0).await {
            Ok(acquired) => acquired,
            Err(e) => {
                warn!(error = %e, backend = %backend.addr, "Backend connect failed");
                return upstream_failed(client, ctx, route, &backend, start, 502, "Bad Gateway")
                    .await;
            }
        };
        let (sent, h, b) =
            write_head_and_body(upstream.stream(), head_out, buf, body_start..body_end).await;
        head_out = h;
        buf = b;
        if sent.is_err() {
            if reused && replayable && attempt == 0 {
                attempt += 1;
                continue;
            }
            return upstream_failed(client, ctx, route, &backend, start, 502, "Bad Gateway").await;
        }
        if !body_complete {
            if expects_continue {
                let (written, _) = client
                    .write_all(b"HTTP/1.1 100 Continue\r\n\r\n".to_vec())
                    .await;
                if written.is_err() {
                    return None;
                }
            }
            match stream_request_body(
                client,
                upstream.stream(),
                ctx,
                head.framing,
                body_remaining,
                chunked.take(),
            )
            .await
            {
                Ok(rest) => leftover = Some(rest),
                Err(BodyError::Client) => return None,
                Err(BodyError::Malformed) => {
                    return reply(
                        client,
                        buf,
                        &head,
                        400,
                        "Bad Request",
                        "Malformed request body.",
                        false,
                    )
                    .await;
                }
                Err(BodyError::Upstream) => {
                    return upstream_failed(
                        client,
                        ctx,
                        route,
                        &backend,
                        start,
                        502,
                        "Bad Gateway",
                    )
                    .await;
                }
            }
        }
        let resp_buf = ctx.relay_buffers.borrow_mut().take();
        match read_response_head(
            upstream.stream(),
            resp_buf,
            is_head_request,
            client,
            ctx.shared.timeouts.upstream,
        )
        .await
        {
            Ok((response, resp)) => break (upstream, response, resp),
            Err(UpstreamError::NoResponse) if reused && replayable && attempt == 0 => {
                attempt += 1;
                continue;
            }
            Err(UpstreamError::ClientGone) => return None,
            Err(UpstreamError::Timeout) => {
                return upstream_failed(
                    client,
                    ctx,
                    route,
                    &backend,
                    start,
                    504,
                    "Gateway Timeout",
                )
                .await;
            }
            Err(UpstreamError::NoResponse | UpstreamError::Protocol) => {
                return upstream_failed(client, ctx, route, &backend, start, 502, "Bad Gateway")
                    .await;
            }
        }
    };

    let outcome = relay_response(
        client,
        upstream.stream(),
        resp,
        &response,
        ctx.shared.timeouts.upstream,
    )
    .await;

    let elapsed = start.elapsed();
    let status = response.status;
    record_result(ctx, route, &backend, status, elapsed);
    if let Some(span) = &span {
        span.record("http.response.status_code", status);
    }
    debug!(status, latency_us = elapsed.as_micros() as u64, backend = %backend.addr, route = %route.name, "Request proxied");

    if outcome.complete && outcome.upstream_reusable {
        ctx.upstreams.borrow_mut().put(upstream);
    }
    ctx.head_buffers.borrow_mut().give(head_out);
    if let Some(resp) = outcome.buffer {
        ctx.relay_buffers.borrow_mut().give(resp);
    }

    let keep_alive =
        head.keep_alive && response.keep_alive && outcome.complete && outcome.client_alive;
    if !keep_alive {
        return None;
    }
    match leftover {
        Some(rest) => {
            buf.clear();
            buf.extend_from_slice(&rest);
        }
        None => {
            buf.drain(..body_end);
        }
    }
    Some(buf)
}

struct Rejection {
    status: u16,
    reason: &'static str,
    message: &'static str,
}

fn select_backend<'s>(
    state: &'s RuntimeState,
    buf: &[u8],
    head: &RequestHead,
    client_ip: IpAddr,
    ctx: &WorkerContext,
    start: Instant,
) -> Result<(&'s Route, Arc<Backend>), Rejection> {
    let headers = ParsedHeaders { buf, head };
    let request = RequestContext {
        method: text(buf, head.method.clone()),
        path: text(buf, head.target.clone()),
        headers: &headers,
        client_ip,
        request_id: ctx.next_request_id(),
        start_time: start,
    };
    let route = state.route_table.match_route(&request).ok_or(Rejection {
        status: 404,
        reason: "Not Found",
        message: "No route matched for this request.",
    })?;
    let backend = route
        .balancer
        .select(&route.pool, client_ip)
        .ok_or(Rejection {
            status: 503,
            reason: "Service Unavailable",
            message: "No healthy backends available.",
        })?;
    Ok((route, backend))
}

async fn acquire_upstream(
    ctx: &WorkerContext,
    addr: SocketAddr,
    force_new: bool,
) -> io::Result<(Upstream, bool)> {
    let timeouts = ctx.shared.timeouts;
    pool::acquire(
        &ctx.upstreams,
        &ctx.limiter,
        addr,
        force_new,
        timeouts.upstream_connect,
        timeouts.upstream,
    )
    .await
}

enum BodyError {
    Client,
    Upstream,
    Malformed,
}

/// Streams the part of the request body that was not in the head buffer. Returns any bytes that
/// arrived after the body (a pipelined next request).
async fn stream_request_body(
    client: &TcpStream,
    upstream: &TcpStream,
    ctx: &WorkerContext,
    framing: BodyFraming,
    mut remaining: u64,
    mut chunked: Option<ChunkedTracker>,
) -> Result<Vec<u8>, BodyError> {
    let mut relay = ctx.relay_buffers.borrow_mut().take();
    let mut rest = Vec::new();
    loop {
        let done = match framing {
            BodyFraming::Length(_) => remaining == 0,
            BodyFraming::Chunked => chunked.as_ref().is_none_or(ChunkedTracker::is_done),
            BodyFraming::Empty | BodyFraming::UntilClose => true,
        };
        if done {
            break;
        }
        let n = match tokio::time::timeout(ctx.shared.timeouts.header, read_fresh(client, relay))
            .await
        {
            Ok((Ok(n), filled)) if n > 0 => {
                relay = filled;
                n
            }
            _ => return Err(BodyError::Client),
        };
        let body_len = match framing {
            BodyFraming::Length(_) => {
                let take = (n as u64).min(remaining) as usize;
                remaining -= take as u64;
                take
            }
            _ => match chunked.as_mut() {
                Some(tracker) => tracker
                    .feed(&relay[..n])
                    .map_err(|_| BodyError::Malformed)?,
                None => n,
            },
        };
        let (written, returned) = write_range(upstream, relay, 0..body_len).await;
        relay = returned;
        written.map_err(|_| BodyError::Upstream)?;
        if body_len < n {
            rest.extend_from_slice(&relay[body_len..n]);
            break;
        }
    }
    ctx.relay_buffers.borrow_mut().give(relay);
    Ok(rest)
}

enum UpstreamError {
    /// The backend closed or failed before sending a single byte (safe to retry when idempotent).
    NoResponse,
    Timeout,
    Protocol,
    ClientGone,
}

/// Reads the final response head, forwarding any interim (1xx) responses to the client.
async fn read_response_head(
    upstream: &TcpStream,
    mut resp: Vec<u8>,
    is_head_request: bool,
    client: &TcpStream,
    timeout: Duration,
) -> Result<(ResponseHead, Vec<u8>), UpstreamError> {
    let mut received_any = false;
    loop {
        if !resp.is_empty() {
            match http1::parse_response(&resp, is_head_request) {
                Ok(Some(response)) if response.status == 101 => {
                    return Err(UpstreamError::Protocol)
                }
                Ok(Some(response)) if response.status < 200 => {
                    let head_len = response.head_len;
                    let (written, returned) = write_range(client, resp, 0..head_len).await;
                    resp = returned;
                    if written.is_err() {
                        return Err(UpstreamError::ClientGone);
                    }
                    resp.drain(..head_len);
                    continue;
                }
                Ok(Some(response)) => return Ok((response, resp)),
                Ok(None) => {}
                Err(_) => return Err(UpstreamError::Protocol),
            }
        }
        match tokio::time::timeout(timeout, read_more(upstream, resp)).await {
            Err(_) => return Err(UpstreamError::Timeout),
            Ok((Ok(0), _)) | Ok((Err(_), _)) => {
                return Err(if received_any {
                    UpstreamError::Protocol
                } else {
                    UpstreamError::NoResponse
                });
            }
            Ok((Ok(_), filled)) => {
                received_any = true;
                resp = filled;
            }
        }
    }
}

struct RelayOutcome {
    /// The whole response reached the client.
    complete: bool,
    /// Writing to the client never failed.
    client_alive: bool,
    /// The backend connection is at a clean message boundary and allows keep-alive.
    upstream_reusable: bool,
    /// The relay buffer, unless it was lost to a timed-out read.
    buffer: Option<Vec<u8>>,
}

/// Relays the response (head already in `resp`) from the backend to the client.
///
/// Every chunk is read into `resp` and the same buffer is written to the client: zero userspace
/// copies. Framing is tracked only to know where the message ends.
async fn relay_response(
    client: &TcpStream,
    upstream: &TcpStream,
    mut resp: Vec<u8>,
    response: &ResponseHead,
    timeout: Duration,
) -> RelayOutcome {
    let head_len = response.head_len;
    let mut outcome = RelayOutcome {
        complete: true,
        client_alive: true,
        upstream_reusable: response.keep_alive,
        buffer: None,
    };
    let mut remaining: u64 = 0;
    let mut tracker = ChunkedTracker::new();
    let first_len = match response.framing {
        BodyFraming::Empty => {
            outcome.upstream_reusable &= resp.len() == head_len;
            head_len
        }
        BodyFraming::Length(n) => {
            let in_buf = (resp.len() - head_len) as u64;
            outcome.upstream_reusable &= in_buf <= n;
            remaining = n - in_buf.min(n);
            head_len + in_buf.min(n) as usize
        }
        BodyFraming::Chunked => match tracker.feed(&resp[head_len..]) {
            Ok(consumed) => {
                outcome.upstream_reusable &=
                    !tracker.is_done() || head_len + consumed == resp.len();
                head_len + consumed
            }
            Err(_) => {
                outcome.complete = false;
                outcome.upstream_reusable = false;
                outcome.buffer = Some(resp);
                return outcome;
            }
        },
        BodyFraming::UntilClose => {
            outcome.upstream_reusable = false;
            resp.len()
        }
    };
    let (written, returned) = write_range(client, resp, 0..first_len).await;
    resp = returned;
    if written.is_err() {
        outcome.client_alive = false;
        outcome.complete = false;
        outcome.upstream_reusable = false;
        outcome.buffer = Some(resp);
        return outcome;
    }

    loop {
        let more = match response.framing {
            BodyFraming::Length(_) => remaining > 0,
            BodyFraming::Chunked => !tracker.is_done(),
            BodyFraming::UntilClose => true,
            BodyFraming::Empty => false,
        };
        if !more {
            break;
        }
        let n = match tokio::time::timeout(timeout, read_fresh(upstream, resp)).await {
            Err(_) => {
                outcome.complete = false;
                outcome.upstream_reusable = false;
                return outcome; // the buffer stays with the cancelled read
            }
            Ok((result, filled)) => {
                resp = filled;
                match result {
                    Ok(0) if response.framing == BodyFraming::UntilClose => break,
                    Ok(n) if n > 0 => n,
                    _ => {
                        outcome.complete = false;
                        outcome.upstream_reusable = false;
                        break;
                    }
                }
            }
        };
        let body_len = match response.framing {
            BodyFraming::Length(_) => {
                let take = (n as u64).min(remaining) as usize;
                remaining -= take as u64;
                outcome.upstream_reusable &= take == n;
                take
            }
            BodyFraming::Chunked => match tracker.feed(&resp[..n]) {
                Ok(consumed) => {
                    outcome.upstream_reusable &= consumed == n;
                    consumed
                }
                Err(_) => {
                    outcome.complete = false;
                    outcome.upstream_reusable = false;
                    break;
                }
            },
            _ => n,
        };
        let (written, returned) = write_range(client, resp, 0..body_len).await;
        resp = returned;
        if written.is_err() {
            outcome.client_alive = false;
            outcome.complete = false;
            outcome.upstream_reusable = false;
            break;
        }
    }
    outcome.buffer = Some(resp);
    outcome
}

fn record_result(
    ctx: &WorkerContext,
    route: &Route,
    backend: &Backend,
    status: u16,
    elapsed: Duration,
) {
    if status >= 500 {
        backend.record_failure();
        ctx.shared
            .breakers
            .record_failure(backend.id, BREAKER_THRESHOLD);
    } else {
        backend.record_success(elapsed.as_micros() as u64);
        ctx.shared.breakers.record_success(backend.id);
    }
    route.metrics.record(status, elapsed.as_secs_f64());
    backend.response_histogram.record(elapsed.as_secs_f64());
}

/// Records a failed upstream exchange and sends an error page, then closes the connection.
async fn upstream_failed(
    client: &TcpStream,
    ctx: &WorkerContext,
    route: &Route,
    backend: &Backend,
    start: Instant,
    status: u16,
    reason: &'static str,
) -> Option<Vec<u8>> {
    record_result(ctx, route, backend, status, start.elapsed());
    warn!(status, backend = %backend.addr, route = %route.name, "Upstream request failed");
    let message = if status == 504 {
        "Upstream timed out."
    } else {
        "Upstream connection failed."
    };
    let _ = client
        .write_all(http1::simple_response(status, reason, message, false))
        .await;
    None
}

/// Sends a proxy-generated response. Keeps the connection only when `keep_alive` is set.
async fn reply(
    client: &TcpStream,
    mut buf: Vec<u8>,
    head: &RequestHead,
    status: u16,
    reason: &'static str,
    message: &'static str,
    keep_alive: bool,
) -> Option<Vec<u8>> {
    let (written, _) = client
        .write_all(http1::simple_response(status, reason, message, keep_alive))
        .await;
    if written.is_err() || !keep_alive {
        return None;
    }
    buf.drain(..head.head_len);
    Some(buf)
}

/// Header access over a parsed head without building a header map.
struct ParsedHeaders<'a> {
    buf: &'a [u8],
    head: &'a RequestHead,
}

impl HeaderLookup for ParsedHeaders<'_> {
    fn header(&self, name: &str) -> Option<&str> {
        self.head
            .headers
            .iter()
            .find(|h| self.buf[h.name.clone()].eq_ignore_ascii_case(name.as_bytes()))
            .and_then(|h| std::str::from_utf8(&self.buf[h.value.clone()]).ok())
    }
}

fn text(buf: &[u8], range: Range<usize>) -> &str {
    std::str::from_utf8(&buf[range]).unwrap_or("")
}

/// Reads into the unused capacity of `buf` (appending), growing it first if it is full.
async fn read_more(stream: &TcpStream, mut buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
    use tokio_uring::buf::BoundedBuf;

    if buf.len() == buf.capacity() {
        buf.reserve(buf.capacity().max(INITIAL_CLIENT_BUFFER));
    }
    let len = buf.len();
    let (result, slice) = stream.read(buf.slice(len..)).await;
    (result, slice.into_inner())
}

/// Reads into `buf` from its start, replacing its contents.
async fn read_fresh(stream: &TcpStream, mut buf: Vec<u8>) -> (io::Result<usize>, Vec<u8>) {
    buf.clear();
    stream.read(buf).await
}

/// Writes `buf[range]` completely, handing the buffer back.
async fn write_range(
    stream: &TcpStream,
    buf: Vec<u8>,
    range: Range<usize>,
) -> (io::Result<()>, Vec<u8>) {
    use tokio_uring::buf::BoundedBuf;

    if range.is_empty() {
        return (Ok(()), buf);
    }
    let (result, slice) = stream.write_all(buf.slice(range)).await;
    (result, slice.into_inner())
}

/// Sends the serialized head and the already-buffered body bytes with `writev`, retrying short
/// writes, and hands both buffers back.
async fn write_head_and_body(
    stream: &TcpStream,
    head: Vec<u8>,
    body: Vec<u8>,
    body_range: Range<usize>,
) -> (io::Result<()>, Vec<u8>, Vec<u8>) {
    use tokio_uring::buf::BoundedBuf;

    let mut head_range = 0..head.len();
    let mut body_range = body_range;
    let mut head = Some(head);
    let mut body = Some(body);
    loop {
        let send_head = !head_range.is_empty();
        let send_body = !body_range.is_empty();
        if !send_head && !send_body {
            return (
                Ok(()),
                head.expect("head buffer present"),
                body.expect("body buffer present"),
            );
        }
        let mut slices = Vec::with_capacity(2);
        if send_head {
            slices.push(
                head.take()
                    .expect("head buffer present")
                    .slice(head_range.clone()),
            );
        }
        if send_body {
            slices.push(
                body.take()
                    .expect("body buffer present")
                    .slice(body_range.clone()),
            );
        }
        let (result, mut returned) = stream.writev(slices).await;
        if send_body {
            body = Some(
                returned
                    .pop()
                    .expect("writev returns every slice")
                    .into_inner(),
            );
        }
        if send_head {
            head = Some(
                returned
                    .pop()
                    .expect("writev returns every slice")
                    .into_inner(),
            );
        }
        match result {
            Ok(0) => {
                let err = io::Error::from(io::ErrorKind::WriteZero);
                return (
                    Err(err),
                    head.expect("head buffer present"),
                    body.expect("body buffer present"),
                );
            }
            Ok(mut n) => {
                let from_head = n.min(head_range.len());
                head_range.start += from_head;
                n -= from_head;
                body_range.start += n.min(body_range.len());
            }
            Err(e) => {
                return (
                    Err(e),
                    head.expect("head buffer present"),
                    body.expect("body buffer present"),
                )
            }
        }
    }
}
