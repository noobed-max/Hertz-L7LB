//! HTTP/1.1 framing used by the io_uring engine and the benchmarking tools.
//!
//! Everything here is pure (no I/O) so it can be unit tested directly. Parsed heads store byte
//! *offsets* into the read buffer instead of borrowed slices: the buffer's ownership moves into
//! io_uring operations while a request is in flight, so nothing may keep borrowing it.

use std::fmt::Write as _;
use std::net::IpAddr;
use std::ops::Range;

use smallvec::SmallVec;

/// Largest request or response head the engine accepts.
pub const MAX_HEAD_BYTES: usize = 16 * 1024;

/// Largest number of header fields the engine accepts in one head.
pub const MAX_HEADERS: usize = 96;

/// How the end of a message body is determined (RFC 9112, section 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BodyFraming {
    /// No body follows the head.
    Empty,
    /// Exactly this many bytes follow the head.
    Length(u64),
    /// The body uses chunked transfer coding.
    Chunked,
    /// The body ends when the sender closes the connection (responses only).
    UntilClose,
}

/// Why a head could not be parsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeadError {
    /// The head is larger than [`MAX_HEAD_BYTES`].
    TooLarge,
    /// The head has more than [`MAX_HEADERS`] fields.
    TooManyHeaders,
    /// The bytes are not valid HTTP/1.x.
    Malformed,
    /// Framing headers are contradictory (a request-smuggling vector), e.g. both
    /// `Transfer-Encoding` and `Content-Length`, or conflicting `Content-Length` values.
    AmbiguousFraming,
}

/// Byte ranges of one header field within the head buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HeaderSpan {
    pub name: Range<usize>,
    pub value: Range<usize>,
    /// The whole field line, including its trailing CRLF.
    pub line: Range<usize>,
}

/// A parsed request head. Ranges index into the buffer that was parsed.
#[derive(Debug, Clone)]
pub struct RequestHead {
    /// Length of the head including the blank line that ends it.
    pub head_len: usize,
    pub method: Range<usize>,
    /// Request target (origin form, including any query string).
    pub target: Range<usize>,
    /// The request line including its CRLF.
    pub request_line: Range<usize>,
    /// Minor HTTP version: 0 for HTTP/1.0, 1 for HTTP/1.1.
    pub minor_version: u8,
    pub headers: SmallVec<[HeaderSpan; 24]>,
    pub framing: BodyFraming,
    pub keep_alive: bool,
    /// The client asked to switch protocols (`Connection: upgrade`).
    pub upgrade: bool,
}

/// A parsed response head. Ranges index into the buffer that was parsed.
#[derive(Debug, Clone)]
pub struct ResponseHead {
    pub head_len: usize,
    pub status: u16,
    pub framing: BodyFraming,
    pub keep_alive: bool,
}

/// Parses a request head from the start of `buf`.
///
/// Returns `Ok(None)` when more bytes are needed.
pub fn parse_request(buf: &[u8]) -> Result<Option<RequestHead>, HeadError> {
    let mut fields = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut fields);
    let head_len = match req.parse(buf) {
        Ok(httparse::Status::Complete(n)) => n,
        Ok(httparse::Status::Partial) => {
            return if buf.len() >= MAX_HEAD_BYTES {
                Err(HeadError::TooLarge)
            } else {
                Ok(None)
            };
        }
        Err(httparse::Error::TooManyHeaders) => return Err(HeadError::TooManyHeaders),
        Err(_) => return Err(HeadError::Malformed),
    };
    let method = req.method.ok_or(HeadError::Malformed)?;
    let target = req.path.ok_or(HeadError::Malformed)?;
    let minor_version = req.version.ok_or(HeadError::Malformed)?;
    let request_line_end = line_end(buf, 0).ok_or(HeadError::Malformed)?;

    let mut headers: SmallVec<[HeaderSpan; 24]> = SmallVec::new();
    let mut summary = FramingSummary::default();
    for field in req.headers.iter() {
        let span = header_span(buf, field)?;
        summary.observe(field.name, field.value)?;
        headers.push(span);
    }

    let framing = if summary.chunked {
        BodyFraming::Chunked
    } else {
        match summary.content_length {
            Some(0) | None => BodyFraming::Empty,
            Some(n) => BodyFraming::Length(n),
        }
    };
    let keep_alive = summary.keep_alive(minor_version);
    Ok(Some(RequestHead {
        head_len,
        method: offset_range(buf, method.as_bytes()),
        target: offset_range(buf, target.as_bytes()),
        request_line: 0..request_line_end,
        minor_version,
        headers,
        framing,
        keep_alive,
        upgrade: summary.connection_upgrade,
    }))
}

/// Parses a response head from the start of `buf`.
///
/// `request_was_head` must be true when the request method was `HEAD`: such responses never
/// carry a body whatever their headers say. Returns `Ok(None)` when more bytes are needed.
pub fn parse_response(
    buf: &[u8],
    request_was_head: bool,
) -> Result<Option<ResponseHead>, HeadError> {
    let mut fields = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut resp = httparse::Response::new(&mut fields);
    let head_len = match resp.parse(buf) {
        Ok(httparse::Status::Complete(n)) => n,
        Ok(httparse::Status::Partial) => {
            return if buf.len() >= MAX_HEAD_BYTES {
                Err(HeadError::TooLarge)
            } else {
                Ok(None)
            };
        }
        Err(httparse::Error::TooManyHeaders) => return Err(HeadError::TooManyHeaders),
        Err(_) => return Err(HeadError::Malformed),
    };
    let status = resp.code.ok_or(HeadError::Malformed)?;
    let minor_version = resp.version.ok_or(HeadError::Malformed)?;
    let mut summary = FramingSummary::default();
    for field in resp.headers.iter() {
        summary.observe(field.name, field.value)?;
    }
    let bodiless =
        request_was_head || (100..200).contains(&status) || status == 204 || status == 304;
    let framing = if bodiless {
        BodyFraming::Empty
    } else if summary.chunked {
        BodyFraming::Chunked
    } else {
        match summary.content_length {
            Some(0) => BodyFraming::Empty,
            Some(n) => BodyFraming::Length(n),
            None => BodyFraming::UntilClose,
        }
    };
    let keep_alive = summary.keep_alive(minor_version) && framing != BodyFraming::UntilClose;
    Ok(Some(ResponseHead {
        head_len,
        status,
        framing,
        keep_alive,
    }))
}

/// Framing-relevant facts gathered while scanning header fields.
#[derive(Default)]
struct FramingSummary {
    content_length: Option<u64>,
    chunked: bool,
    transfer_encoding_seen: bool,
    connection_close: bool,
    connection_keep_alive: bool,
    connection_upgrade: bool,
}

impl FramingSummary {
    fn observe(&mut self, name: &str, value: &[u8]) -> Result<(), HeadError> {
        if name.eq_ignore_ascii_case("content-length") {
            let text = std::str::from_utf8(value)
                .map_err(|_| HeadError::Malformed)?
                .trim();
            let n: u64 = text.parse().map_err(|_| HeadError::Malformed)?;
            if self.content_length.is_some_and(|old| old != n) {
                return Err(HeadError::AmbiguousFraming);
            }
            self.content_length = Some(n);
        } else if name.eq_ignore_ascii_case("transfer-encoding") {
            self.transfer_encoding_seen = true;
            let text = std::str::from_utf8(value).map_err(|_| HeadError::Malformed)?;
            // Only a final `chunked` coding gives a self-delimiting body.
            let last = text.rsplit(',').next().map(str::trim).unwrap_or("");
            self.chunked = last.eq_ignore_ascii_case("chunked");
        } else if name.eq_ignore_ascii_case("connection") {
            let text = std::str::from_utf8(value).map_err(|_| HeadError::Malformed)?;
            for token in text.split(',').map(str::trim) {
                if token.eq_ignore_ascii_case("close") {
                    self.connection_close = true;
                } else if token.eq_ignore_ascii_case("keep-alive") {
                    self.connection_keep_alive = true;
                } else if token.eq_ignore_ascii_case("upgrade") {
                    self.connection_upgrade = true;
                }
            }
        }
        if self.transfer_encoding_seen && (!self.chunked || self.content_length.is_some()) {
            // A non-chunked transfer coding cannot be delimited, and TE together with CL is the
            // classic smuggling setup; reject both instead of guessing.
            return Err(HeadError::AmbiguousFraming);
        }
        Ok(())
    }

    fn keep_alive(&self, minor_version: u8) -> bool {
        if minor_version == 0 {
            self.connection_keep_alive && !self.connection_close
        } else {
            !self.connection_close
        }
    }
}

/// Tracks where a chunked body ends without copying or decoding it.
///
/// Bytes are forwarded verbatim; the tracker only follows chunk boundaries so the proxy knows
/// when the message is complete and the connection can be reused.
#[derive(Debug, Clone)]
pub struct ChunkedTracker {
    state: ChunkState,
    size: u64,
    data_len: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChunkState {
    Size,
    Extension,
    SizeLf,
    Data,
    DataCr,
    DataLf,
    TrailerStart,
    TrailerLine,
    EndLf,
    Done,
}

/// The chunked body is malformed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChunkError;

impl Default for ChunkedTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ChunkedTracker {
    pub fn new() -> Self {
        Self {
            state: ChunkState::Size,
            size: 0,
            data_len: 0,
        }
    }

    /// Total payload bytes seen so far (chunk data only, excluding chunk framing).
    pub fn data_len(&self) -> u64 {
        self.data_len
    }

    /// True once the final chunk and trailer section have been seen.
    pub fn is_done(&self) -> bool {
        self.state == ChunkState::Done
    }

    /// Advances over `data` and returns how many bytes belong to the body.
    ///
    /// The result is less than `data.len()` only when the body ended inside `data`.
    pub fn feed(&mut self, data: &[u8]) -> Result<usize, ChunkError> {
        let mut i = 0;
        while i < data.len() && self.state != ChunkState::Done {
            let byte = data[i];
            match self.state {
                ChunkState::Size => match byte {
                    b'0'..=b'9' | b'a'..=b'f' | b'A'..=b'F' => {
                        let digit = (byte as char).to_digit(16).ok_or(ChunkError)? as u64;
                        self.size = self
                            .size
                            .checked_mul(16)
                            .and_then(|s| s.checked_add(digit))
                            .ok_or(ChunkError)?;
                    }
                    b';' | b' ' | b'\t' => self.state = ChunkState::Extension,
                    b'\r' => self.state = ChunkState::SizeLf,
                    _ => return Err(ChunkError),
                },
                ChunkState::Extension => {
                    if byte == b'\r' {
                        self.state = ChunkState::SizeLf;
                    }
                }
                ChunkState::SizeLf => {
                    if byte != b'\n' {
                        return Err(ChunkError);
                    }
                    self.state = if self.size == 0 {
                        ChunkState::TrailerStart
                    } else {
                        ChunkState::Data
                    };
                }
                ChunkState::Data => {
                    let available = (data.len() - i) as u64;
                    let take = available.min(self.size);
                    self.size -= take;
                    self.data_len += take;
                    i += take as usize;
                    if self.size == 0 {
                        self.state = ChunkState::DataCr;
                    }
                    continue;
                }
                ChunkState::DataCr => {
                    if byte != b'\r' {
                        return Err(ChunkError);
                    }
                    self.state = ChunkState::DataLf;
                }
                ChunkState::DataLf => {
                    if byte != b'\n' {
                        return Err(ChunkError);
                    }
                    self.state = ChunkState::Size;
                }
                ChunkState::TrailerStart => {
                    self.state = if byte == b'\r' {
                        ChunkState::EndLf
                    } else {
                        ChunkState::TrailerLine
                    };
                }
                ChunkState::TrailerLine => {
                    if byte == b'\n' {
                        self.state = ChunkState::TrailerStart;
                    }
                }
                ChunkState::EndLf => {
                    if byte != b'\n' {
                        return Err(ChunkError);
                    }
                    self.state = ChunkState::Done;
                }
                ChunkState::Done => unreachable!("loop condition excludes Done"),
            }
            i += 1;
        }
        Ok(i)
    }
}

/// Headers that apply to a single connection and must not be forwarded (RFC 9110, 7.6.1).
const HOP_BY_HOP: [&str; 7] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "te",
    "upgrade",
    "trailer",
    "proxy-authorization",
];

/// Serializes the request head sent upstream into `out` (cleared first).
///
/// Keeps the request line and end-to-end headers byte-for-byte, drops hop-by-hop headers and
/// any header named in `Connection`, appends the client to `X-Forwarded-For`, and adds `extra`
/// headers (used for trace-context propagation). Headers whose names appear in `replace` are
/// dropped from the client's copy so `extra` can supply new values.
pub fn write_upstream_head(
    buf: &[u8],
    head: &RequestHead,
    client_ip: IpAddr,
    replace: &[&str],
    extra: &[(&str, &str)],
    out: &mut Vec<u8>,
) {
    out.clear();
    out.extend_from_slice(&buf[head.request_line.clone()]);
    let connection_named = connection_tokens(buf, head);
    let mut forwarded_for: Option<&[u8]> = None;
    for span in &head.headers {
        let name = &buf[span.name.clone()];
        if name.eq_ignore_ascii_case(b"x-forwarded-for") {
            forwarded_for = Some(&buf[span.value.clone()]);
            continue;
        }
        let drop = HOP_BY_HOP
            .iter()
            .any(|h| name.eq_ignore_ascii_case(h.as_bytes()))
            || connection_named
                .iter()
                .any(|t| name.eq_ignore_ascii_case(t))
            || replace
                .iter()
                .any(|r| name.eq_ignore_ascii_case(r.as_bytes()));
        if !drop {
            out.extend_from_slice(&buf[span.line.clone()]);
        }
    }
    out.extend_from_slice(b"X-Forwarded-For: ");
    if let Some(previous) = forwarded_for {
        out.extend_from_slice(previous);
        out.extend_from_slice(b", ");
    }
    let mut ip_text = String::with_capacity(39);
    // Writing to a String cannot fail.
    let _ = write!(ip_text, "{client_ip}");
    out.extend_from_slice(ip_text.as_bytes());
    out.extend_from_slice(b"\r\n");
    for (name, value) in extra {
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"\r\n");
}

/// Builds a complete proxy-generated response (error pages, rate-limit replies).
pub fn simple_response(status: u16, reason: &str, message: &str, keep_alive: bool) -> Vec<u8> {
    let connection = if keep_alive { "keep-alive" } else { "close" };
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
         X-Hertz-Error: true\r\nConnection: {connection}\r\n\r\n{message}",
        message.len()
    )
    .into_bytes()
}

/// Header names listed in the request's `Connection` field(s).
fn connection_tokens<'a>(buf: &'a [u8], head: &RequestHead) -> SmallVec<[&'a [u8]; 4]> {
    let mut tokens = SmallVec::new();
    for span in &head.headers {
        if buf[span.name.clone()].eq_ignore_ascii_case(b"connection") {
            for token in buf[span.value.clone()].split(|&b| b == b',') {
                let token = token.trim_ascii();
                if !token.is_empty() {
                    tokens.push(token);
                }
            }
        }
    }
    tokens
}

fn header_span(buf: &[u8], field: &httparse::Header<'_>) -> Result<HeaderSpan, HeadError> {
    let name = offset_range(buf, field.name.as_bytes());
    let value = offset_range(buf, field.value);
    let end = line_end(buf, value.end).ok_or(HeadError::Malformed)?;
    Ok(HeaderSpan {
        line: name.start..end,
        name,
        value,
    })
}

/// Offset range of `part`, which must be a subslice of `buf` (as returned by httparse).
fn offset_range(buf: &[u8], part: &[u8]) -> Range<usize> {
    let start = part.as_ptr() as usize - buf.as_ptr() as usize;
    start..start + part.len()
}

/// Index just past the next `\n` at or after `from`.
fn line_end(buf: &[u8], from: usize) -> Option<usize> {
    buf[from..]
        .iter()
        .position(|&b| b == b'\n')
        .map(|p| from + p + 1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(text: &str) -> RequestHead {
        parse_request(text.as_bytes())
            .expect("valid request")
            .expect("complete request")
    }

    #[test]
    fn parses_simple_get() {
        let raw = "GET /api/users?x=1 HTTP/1.1\r\nHost: a\r\nUser-Agent: t\r\n\r\n";
        let head = request(raw);
        assert_eq!(head.head_len, raw.len());
        assert_eq!(&raw[head.method.clone()], "GET");
        assert_eq!(&raw[head.target.clone()], "/api/users?x=1");
        assert_eq!(head.framing, BodyFraming::Empty);
        assert!(head.keep_alive);
        assert_eq!(head.headers.len(), 2);
        assert_eq!(&raw[head.headers[0].line.clone()], "Host: a\r\n");
    }

    #[test]
    fn partial_head_needs_more_bytes() {
        assert!(parse_request(b"GET / HTTP/1.1\r\nHost: a\r\n")
            .expect("valid so far")
            .is_none());
    }

    #[test]
    fn content_length_and_chunked_framing() {
        assert_eq!(
            request("POST /u HTTP/1.1\r\nContent-Length: 12\r\n\r\n").framing,
            BodyFraming::Length(12)
        );
        assert_eq!(
            request("POST /u HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").framing,
            BodyFraming::Chunked
        );
    }

    #[test]
    fn rejects_smuggling_shapes() {
        let both = "POST / HTTP/1.1\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n";
        assert_eq!(
            parse_request(both.as_bytes()).unwrap_err(),
            HeadError::AmbiguousFraming
        );
        let conflicting = "POST / HTTP/1.1\r\nContent-Length: 4\r\nContent-Length: 5\r\n\r\n";
        assert_eq!(
            parse_request(conflicting.as_bytes()).unwrap_err(),
            HeadError::AmbiguousFraming
        );
        let gzip_only = "POST / HTTP/1.1\r\nTransfer-Encoding: gzip\r\n\r\n";
        assert_eq!(
            parse_request(gzip_only.as_bytes()).unwrap_err(),
            HeadError::AmbiguousFraming
        );
    }

    #[test]
    fn keep_alive_rules() {
        assert!(!request("GET / HTTP/1.1\r\nConnection: close\r\n\r\n").keep_alive);
        assert!(!request("GET / HTTP/1.0\r\n\r\n").keep_alive);
        assert!(request("GET / HTTP/1.0\r\nConnection: keep-alive\r\n\r\n").keep_alive);
        assert!(
            request("GET / HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n").upgrade
        );
    }

    #[test]
    fn oversized_head_is_rejected() {
        let mut raw = b"GET / HTTP/1.1\r\nX-Big: ".to_vec();
        raw.resize(MAX_HEAD_BYTES + 10, b'a');
        assert_eq!(parse_request(&raw).unwrap_err(), HeadError::TooLarge);
    }

    #[test]
    fn response_framing() {
        let parse = |raw: &str, head: bool| {
            parse_response(raw.as_bytes(), head)
                .expect("valid response")
                .expect("complete response")
        };
        let ok = parse("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok", false);
        assert_eq!(
            (ok.status, ok.framing, ok.keep_alive),
            (200, BodyFraming::Length(2), true)
        );
        assert_eq!(
            parse("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n", true).framing,
            BodyFraming::Empty
        );
        assert_eq!(
            parse("HTTP/1.1 204 No Content\r\n\r\n", false).framing,
            BodyFraming::Empty
        );
        let close = parse("HTTP/1.1 200 OK\r\n\r\n", false);
        assert_eq!(close.framing, BodyFraming::UntilClose);
        assert!(!close.keep_alive);
        assert_eq!(
            parse(
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n",
                false
            )
            .framing,
            BodyFraming::Chunked
        );
        assert!(
            !parse(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                false
            )
            .keep_alive
        );
    }

    #[test]
    fn chunked_tracker_finds_end() {
        let body = b"4\r\nWiki\r\n5;ext=1\r\npedia\r\n0\r\nTrailer: x\r\n\r\nNEXT";
        let mut tracker = ChunkedTracker::new();
        let consumed = tracker.feed(body).expect("valid chunked body");
        assert!(tracker.is_done());
        assert_eq!(tracker.data_len(), 9);
        assert_eq!(&body[consumed..], b"NEXT");
    }

    #[test]
    fn chunked_tracker_handles_byte_by_byte_input() {
        let body = b"a\r\n0123456789\r\n0\r\n\r\n";
        let mut tracker = ChunkedTracker::new();
        for (i, byte) in body.iter().enumerate() {
            assert!(!tracker.is_done(), "finished early at byte {i}");
            assert_eq!(
                tracker
                    .feed(std::slice::from_ref(byte))
                    .expect("valid byte"),
                1
            );
        }
        assert!(tracker.is_done());
    }

    #[test]
    fn chunked_tracker_rejects_garbage() {
        assert!(ChunkedTracker::new().feed(b"zz\r\n").is_err());
        assert!(ChunkedTracker::new().feed(b"2\r\nabX").is_err());
    }

    #[test]
    fn upstream_head_rewrites_hop_by_hop_and_forwarded_for() {
        let raw =
            "GET /p HTTP/1.1\r\nHost: svc\r\nConnection: keep-alive, X-Secret\r\nX-Secret: s\r\n\
                   X-Forwarded-For: 10.0.0.1\r\ntraceparent: old\r\nAccept: */*\r\n\r\n";
        let head = request(raw);
        let mut out = Vec::new();
        let ip: IpAddr = "192.168.1.9".parse().expect("valid ip");
        write_upstream_head(
            raw.as_bytes(),
            &head,
            ip,
            &["traceparent"],
            &[("traceparent", "new")],
            &mut out,
        );
        let text = String::from_utf8(out).expect("utf8 head");
        assert_eq!(
            text,
            "GET /p HTTP/1.1\r\nHost: svc\r\nAccept: */*\r\nX-Forwarded-For: 10.0.0.1, 192.168.1.9\r\n\
             traceparent: new\r\n\r\n"
        );
    }
}
