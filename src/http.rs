//! A small HTTP/1.1 server and client built on `std::net`.
//!
//! Scope is deliberate: one request per connection, no TLS, no keep-alive, no chunked
//! request bodies. Every read has a deadline, every size is capped, and a bounded number of
//! connections are served at once.

#![deny(clippy::indexing_slicing)]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, Result};

/// A parsed request.
#[derive(Debug, Clone)]
pub struct Request {
    /// `GET` or `POST`. A `HEAD` request is passed on as `GET` and answered without a body.
    pub method: String,
    /// Path without the query string.
    pub path: String,
    /// Decoded query parameters in order.
    pub query: Vec<(String, String)>,
    /// Headers with lower-cased names.
    pub headers: Vec<(String, String)>,
    /// Body.
    pub body: Vec<u8>,
}

impl Request {
    /// First query parameter called `name`.
    pub fn param(&self, name: &str) -> Option<&str> {
        self.query
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }

    /// First header called `name` (lower case).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// A response to send.
#[derive(Debug, Clone)]
pub struct Response {
    /// Status code.
    pub status: u16,
    /// `Content-Type`.
    pub content_type: String,
    /// Body.
    pub body: Vec<u8>,
    /// Extra headers.
    pub headers: Vec<(String, String)>,
}

impl Response {
    /// A response with a body.
    pub fn new(status: u16, content_type: &str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            status,
            content_type: content_type.to_owned(),
            body: body.into(),
            headers: Vec::new(),
        }
    }

    /// A plain text response.
    pub fn text(status: u16, body: impl Into<String>) -> Self {
        Self::new(status, "text/plain; charset=utf-8", body.into())
    }

    /// Adds a header.
    pub fn with_header(mut self, k: &str, v: &str) -> Self {
        self.headers.push((k.to_owned(), v.to_owned()));
        self
    }
}

/// Serves requests.
pub trait Handler: Send + Sync + 'static {
    /// Produces a response. Panics are caught and become a 500.
    fn handle(&self, req: &Request) -> Response;
}

impl<F: Fn(&Request) -> Response + Send + Sync + 'static> Handler for F {
    fn handle(&self, req: &Request) -> Response {
        self(req)
    }
}

/// Server limits.
#[derive(Debug, Clone)]
pub struct ServerConfig {
    /// Connections served at once; more get a 503.
    pub max_connections: usize,
    /// Largest request head.
    pub max_head: usize,
    /// Largest request body.
    pub max_body: usize,
    /// Time allowed to receive a whole request.
    pub request_timeout: Duration,
    /// Time allowed to send the response.
    pub write_timeout: Duration,
    /// `Host` values accepted (without port); `*` accepts any.
    pub allowed_hosts: Vec<String>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            max_connections: 64,
            max_head: 16 * 1024,
            max_body: 8 << 20,
            request_timeout: Duration::from_secs(10),
            write_timeout: Duration::from_secs(10),
            allowed_hosts: ["127.0.0.1", "localhost", "[::1]"]
                .map(String::from)
                .to_vec(),
        }
    }
}

/// A running server. Dropping it does not stop it; call [`ServerHandle::shutdown`].
#[derive(Debug)]
pub struct ServerHandle {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl ServerHandle {
    /// The bound address.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stops accepting and waits for the accept loop to end.
    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

/// Binds the first free port in `ports` on `host`.
pub fn bind_in_range(host: &str, ports: std::ops::RangeInclusive<u16>) -> Result<TcpListener> {
    let mut last = None;
    for port in ports {
        match TcpListener::bind((host, port)) {
            Ok(l) => return Ok(l),
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or_else(|| Error::invalid("empty port range"), Error::Io))
}

/// Starts serving on `listener` in a background thread.
pub fn serve(
    listener: TcpListener,
    handler: Arc<dyn Handler>,
    cfg: ServerConfig,
) -> Result<ServerHandle> {
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let stop = Arc::new(AtomicBool::new(false));
    let active = Arc::new(AtomicUsize::new(0));
    let cfg = Arc::new(cfg);
    let stop2 = stop.clone();
    let thread = std::thread::Builder::new()
        .name("http-accept".into())
        .spawn(move || {
            while !stop2.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if active.load(Ordering::SeqCst) >= cfg.max_connections {
                            refuse(stream);
                            continue;
                        }
                        active.fetch_add(1, Ordering::SeqCst);
                        let (h, c, a) = (handler.clone(), cfg.clone(), active.clone());
                        let spawned =
                            std::thread::Builder::new()
                                .name("http-conn".into())
                                .spawn(move || {
                                    connection(stream, &*h, &c);
                                    a.fetch_sub(1, Ordering::SeqCst);
                                });
                        if spawned.is_err() {
                            active.fetch_sub(1, Ordering::SeqCst);
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(50)),
                }
            }
        })?;
    Ok(ServerHandle {
        addr,
        stop,
        thread: Some(thread),
    })
}

fn refuse(mut stream: TcpStream) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_write_timeout(Some(Duration::from_millis(200)));
    let _ = write_response(
        &mut stream,
        &Response::text(503, "too many connections\n"),
        false,
    );
}

fn connection(mut stream: TcpStream, handler: &dyn Handler, cfg: &ServerConfig) {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_nodelay(true);
    let deadline = Instant::now() + cfg.request_timeout;
    let mut head_only = false;
    let resp = match read_request(&mut stream, cfg, deadline) {
        Ok(mut req) => match check_origin(&req, cfg) {
            Some(denied) => denied,
            None => {
                if req.method == "HEAD" {
                    head_only = true;
                    req.method = "GET".to_owned();
                }
                catch_unwind(AssertUnwindSafe(|| handler.handle(&req)))
                    .unwrap_or_else(|_| Response::text(500, "internal error\n"))
            }
        },
        Err(HttpError::Closed) => return,
        Err(HttpError::Status(code, msg)) => Response::text(code, format!("{msg}\n")),
    };
    let _ = stream.set_write_timeout(Some(cfg.write_timeout));
    let _ = write_response(&mut stream, &resp, head_only);
    let _ = stream.shutdown(std::net::Shutdown::Both);
}

/// Rejects requests addressed to an unexpected host (DNS rebinding) and cross-site requests.
fn check_origin(req: &Request, cfg: &ServerConfig) -> Option<Response> {
    let host = req.header("host").unwrap_or_default();
    let bare = host
        .rsplit_once(':')
        .filter(|(h, p)| !p.contains(']') && !h.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        .map_or(host, |(h, _)| h);
    let allowed = cfg
        .allowed_hosts
        .iter()
        .any(|a| a == "*" || a.eq_ignore_ascii_case(bare));
    if !allowed {
        return Some(Response::text(421, "unexpected Host header\n"));
    }
    if let Some(origin) = req.header("origin") {
        let authority = origin.split_once("://").map_or(origin, |(_, a)| a);
        if !authority.eq_ignore_ascii_case(host) {
            return Some(Response::text(
                403,
                "cross-origin requests are not allowed\n",
            ));
        }
    }
    None
}

#[derive(Debug)]
enum HttpError {
    Closed,
    Status(u16, &'static str),
}

fn io_err(e: &std::io::Error) -> HttpError {
    match e.kind() {
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut => {
            HttpError::Status(408, "request timed out")
        }
        _ => HttpError::Closed,
    }
}

/// Reads from `stream` with the deadline applied to each call.
fn read_some(stream: &mut TcpStream, buf: &mut [u8], deadline: Instant) -> std::io::Result<usize> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(std::io::ErrorKind::TimedOut.into());
    }
    stream.set_read_timeout(Some(left))?;
    stream.read(buf)
}

fn read_request(
    stream: &mut TcpStream,
    cfg: &ServerConfig,
    deadline: Instant,
) -> std::result::Result<Request, HttpError> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    let head_end = loop {
        if let Some(p) = find(&buf, b"\r\n\r\n") {
            break p;
        }
        if buf.len() > cfg.max_head {
            return Err(HttpError::Status(431, "request head is too large"));
        }
        let n = read_some(stream, &mut chunk, deadline).map_err(|e| io_err(&e))?;
        if n == 0 {
            return Err(HttpError::Closed);
        }
        buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
    };
    if head_end > cfg.max_head {
        return Err(HttpError::Status(431, "request head is too large"));
    }
    let head = std::str::from_utf8(buf.get(..head_end).unwrap_or_default())
        .map_err(|_| HttpError::Status(400, "request head is not UTF-8"))?;
    let mut req = parse_head(head)?;
    if req.header("transfer-encoding").is_some() {
        return Err(HttpError::Status(
            501,
            "chunked request bodies are not supported",
        ));
    }
    let len = match req.header("content-length") {
        None => 0,
        Some(v) => parse_len(v).ok_or(HttpError::Status(400, "bad Content-Length"))?,
    };
    if len > cfg.max_body {
        return Err(HttpError::Status(413, "request body is too large"));
    }
    let mut body: Vec<u8> = buf.get(head_end + 4..).unwrap_or_default().to_vec();
    if body.len() > len {
        body.truncate(len);
    }
    while body.len() < len {
        let want = (len - body.len()).min(chunk.len());
        let n = read_some(stream, chunk.get_mut(..want).unwrap_or_default(), deadline)
            .map_err(|e| io_err(&e))?;
        if n == 0 {
            return Err(HttpError::Closed);
        }
        body.extend_from_slice(chunk.get(..n).unwrap_or_default());
    }
    req.body = body;
    Ok(req)
}

fn parse_len(v: &str) -> Option<usize> {
    (!v.is_empty() && v.len() <= 12 && v.bytes().all(|b| b.is_ascii_digit()))
        .then(|| v.parse().ok())
        .flatten()
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn parse_head(head: &str) -> std::result::Result<Request, HttpError> {
    let bad = |m: &'static str| HttpError::Status(400, m);
    let mut lines = head.split("\r\n");
    let first = lines.next().ok_or(bad("empty request"))?;
    let mut parts = first.split(' ');
    let (method, target, version) = match (parts.next(), parts.next(), parts.next(), parts.next()) {
        (Some(m), Some(t), Some(v), None) => (m, t, v),
        _ => return Err(bad("malformed request line")),
    };
    if version != "HTTP/1.1" && version != "HTTP/1.0" {
        return Err(HttpError::Status(505, "unsupported HTTP version"));
    }
    if method != "GET" && method != "HEAD" && method != "POST" {
        return Err(HttpError::Status(405, "method not allowed"));
    }
    if !target.starts_with('/') || target.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err(bad("bad request target"));
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut headers = Vec::new();
    for line in lines {
        if headers.len() >= 64 {
            return Err(HttpError::Status(431, "too many headers"));
        }
        let (k, v) = line.split_once(':').ok_or(bad("malformed header"))?;
        if k.is_empty()
            || k.bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control())
        {
            return Err(bad("malformed header name"));
        }
        let k = k.to_ascii_lowercase();
        if (k == "content-length" || k == "host")
            && headers.iter().any(|(e, _): &(String, String)| *e == k)
        {
            return Err(bad("duplicate header"));
        }
        headers.push((k, v.trim().to_owned()));
    }
    Ok(Request {
        method: method.to_owned(),
        path: path.to_owned(),
        query: parse_query(query),
        headers,
        body: Vec::new(),
    })
}

/// Splits `a=1&b=2` and decodes percent escapes and `+`.
pub fn parse_query(q: &str) -> Vec<(String, String)> {
    q.split('&')
        .filter(|p| !p.is_empty())
        .take(64)
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            (percent_decode(k), percent_decode(v))
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        match c {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = b
                    .get(i + 1..i + 3)
                    .and_then(|h| std::str::from_utf8(h).ok());
                match hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                    Some(v) => {
                        out.push(v);
                        i += 2;
                    }
                    None => out.push(b'%'),
                }
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Content Too Large",
        421 => "Misdirected Request",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Internal Server Error",
    }
}

fn write_response(stream: &mut TcpStream, r: &Response, head_only: bool) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\
         X-Content-Type-Options: nosniff\r\nCache-Control: no-store\r\n",
        r.status,
        reason(r.status),
        r.content_type,
        r.body.len()
    );
    for (k, v) in &r.headers {
        if !(k.bytes().chain(v.bytes()).any(|b| b == b'\r' || b == b'\n')) {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    if !head_only {
        stream.write_all(&r.body)?;
    }
    stream.flush()
}

// ---- client ----

/// What a client request returned.
#[derive(Debug)]
pub struct ClientResponse {
    /// Status code.
    pub status: u16,
    /// Body, at most the requested cap.
    pub body: Vec<u8>,
}

/// Fetches an `http://` URL. Redirects are not followed. The whole exchange, including the
/// connection, must finish within `timeout`, and the body may not exceed `max_body` bytes.
pub fn get(url: &str, timeout: Duration, max_body: usize) -> Result<ClientResponse> {
    let deadline = Instant::now() + timeout;
    let rest = url
        .strip_prefix("http://")
        .ok_or_else(|| Error::invalid("only http:// URLs are supported"))?;
    let (authority, path) = rest
        .split_once('/')
        .map_or((rest, "/".to_owned()), |(a, p)| (a, format!("/{p}")));
    if authority.is_empty() || path.bytes().any(|b| b.is_ascii_control() || b == b' ') {
        return Err(Error::invalid("bad URL"));
    }
    let with_port = if authority.contains(':') && !authority.ends_with(']') {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    let addr = with_port
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| Error::invalid("host did not resolve"))?;
    let mut stream = TcpStream::connect_timeout(&addr, timeout)?;
    stream.set_write_timeout(Some(timeout))?;
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {authority}\r\nAccept: text/plain\r\nUser-Agent: cepheid\r\nConnection: close\r\n\r\n"
    )?;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; 8192];
    let head_end = loop {
        if let Some(p) = find(&buf, b"\r\n\r\n") {
            break p;
        }
        if buf.len() > 64 * 1024 {
            return Err(Error::corrupt("response head is too large"));
        }
        let n = read_some(&mut stream, &mut chunk, deadline)?;
        if n == 0 {
            return Err(Error::corrupt(
                "connection closed before the response head ended",
            ));
        }
        buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
    };
    let head = std::str::from_utf8(buf.get(..head_end).unwrap_or_default())
        .map_err(|_| Error::corrupt("response head is not UTF-8"))?;
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .and_then(|l| l.split(' ').nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| Error::corrupt("bad status line"))?;
    let mut length: Option<usize> = None;
    let mut chunked = false;
    for l in lines {
        if let Some((k, v)) = l.split_once(':') {
            match k.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = parse_len(v.trim()),
                "transfer-encoding" => chunked = v.to_ascii_lowercase().contains("chunked"),
                _ => {}
            }
        }
    }
    if length.is_some_and(|l| l > max_body) {
        return Err(Error::limit(format!(
            "response is larger than {max_body} bytes"
        )));
    }
    let mut rest = buf.get(head_end + 4..).unwrap_or_default().to_vec();
    let body = if chunked {
        let mut src = Source {
            stream: &mut stream,
            buf: std::mem::take(&mut rest),
            deadline,
        };
        decode_chunked(&mut src, max_body)?
    } else {
        loop {
            if length.is_some_and(|l| rest.len() >= l) {
                break;
            }
            if rest.len() > max_body {
                return Err(Error::limit(format!(
                    "response is larger than {max_body} bytes"
                )));
            }
            let n = read_some(&mut stream, &mut chunk, deadline)?;
            if n == 0 {
                break;
            }
            rest.extend_from_slice(chunk.get(..n).unwrap_or_default());
        }
        if let Some(l) = length {
            if rest.len() < l {
                return Err(Error::corrupt(
                    "response body is shorter than Content-Length",
                ));
            }
            rest.truncate(l);
        }
        rest
    };
    Ok(ClientResponse { status, body })
}

/// Bytes arriving from a socket, with whatever was already buffered.
struct Source<'a> {
    stream: &'a mut TcpStream,
    buf: Vec<u8>,
    deadline: Instant,
}

trait ByteSource {
    /// Appends at least one more byte to the internal buffer, or errors at end of stream.
    fn fill(&mut self) -> Result<()>;
    fn buffer(&mut self) -> &mut Vec<u8>;
}

impl ByteSource for Source<'_> {
    fn fill(&mut self) -> Result<()> {
        let mut chunk = [0u8; 8192];
        let n = read_some(self.stream, &mut chunk, self.deadline)?;
        if n == 0 {
            return Err(Error::corrupt("connection closed inside a chunked body"));
        }
        self.buf
            .extend_from_slice(chunk.get(..n).unwrap_or_default());
        Ok(())
    }
    fn buffer(&mut self) -> &mut Vec<u8> {
        &mut self.buf
    }
}

fn take_line(src: &mut dyn ByteSource, max: usize) -> Result<String> {
    loop {
        if let Some(p) = find(src.buffer(), b"\r\n") {
            let line: Vec<u8> = src.buffer().drain(..p + 2).take(p).collect();
            return String::from_utf8(line)
                .map_err(|_| Error::corrupt("chunk header is not UTF-8"));
        }
        if src.buffer().len() > max {
            return Err(Error::corrupt("chunk header line is too long"));
        }
        src.fill()?;
    }
}

fn decode_chunked(src: &mut dyn ByteSource, max_body: usize) -> Result<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line = take_line(src, 1024)?;
        let size_text = line.split(';').next().unwrap_or_default().trim();
        if size_text.is_empty() || size_text.len() > 8 {
            return Err(Error::corrupt("bad chunk size"));
        }
        let size =
            usize::from_str_radix(size_text, 16).map_err(|_| Error::corrupt("bad chunk size"))?;
        if size == 0 {
            // Trailers end with an empty line.
            for _ in 0..64 {
                if take_line(src, 8192)?.is_empty() {
                    return Ok(body);
                }
            }
            return Err(Error::corrupt("too many trailer lines"));
        }
        if body.len().saturating_add(size) > max_body {
            return Err(Error::limit(format!(
                "response is larger than {max_body} bytes"
            )));
        }
        while src.buffer().len() < size + 2 {
            src.fill()?;
        }
        let data: Vec<u8> = src.buffer().drain(..size + 2).collect();
        if data.get(size..) != Some(b"\r\n") {
            return Err(Error::corrupt("chunk is not followed by CRLF"));
        }
        body.extend_from_slice(data.get(..size).unwrap_or_default());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    struct Mem(Vec<u8>, Vec<u8>);
    impl ByteSource for Mem {
        fn fill(&mut self) -> Result<()> {
            if self.1.is_empty() {
                return Err(Error::corrupt("eof"));
            }
            let n = self.1.len().min(7);
            let moved: Vec<u8> = self.1.drain(..n).collect();
            self.0.extend(moved);
            Ok(())
        }
        fn buffer(&mut self) -> &mut Vec<u8> {
            &mut self.0
        }
    }

    fn chunked(parts: &[Vec<u8>]) -> Vec<u8> {
        let mut out = Vec::new();
        for p in parts.iter().filter(|p| !p.is_empty()) {
            out.extend(format!("{:x}\r\n", p.len()).bytes());
            out.extend(p);
            out.extend(b"\r\n");
        }
        out.extend(b"0\r\n\r\n");
        out
    }

    proptest! {
        #[test]
        fn chunked_bodies_round_trip(parts in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..100), 0..10)) {
            let want: Vec<u8> = parts.concat();
            let mut src = Mem(Vec::new(), chunked(&parts));
            prop_assert_eq!(decode_chunked(&mut src, 1 << 20).unwrap(), want);
        }

        #[test]
        fn hostile_chunked_input_never_panics(raw in proptest::collection::vec(any::<u8>(), 0..300)) {
            let mut src = Mem(Vec::new(), raw);
            let _ = decode_chunked(&mut src, 1000);
        }

        #[test]
        fn hostile_request_heads_never_panic(head in "\\PC{0,300}") {
            let _ = parse_head(&head);
        }
    }

    #[test]
    fn chunked_decoding_enforces_the_cap() {
        let mut src = Mem(Vec::new(), chunked(&[vec![1; 50], vec![2; 50]]));
        assert!(decode_chunked(&mut src, 60).is_err());
        let mut src = Mem(Vec::new(), b"ffffffff\r\n".to_vec());
        assert!(decode_chunked(&mut src, 1 << 20).is_err());
        let mut src = Mem(Vec::new(), b"zz\r\n".to_vec());
        assert!(decode_chunked(&mut src, 1 << 20).is_err());
    }

    #[test]
    fn query_strings_decode() {
        let q = parse_query("query=sum%28rate%28x%5B5m%5D%29%29&a=b+c&flag&bad=%zz");
        assert_eq!(q[0], ("query".into(), "sum(rate(x[5m]))".into()));
        assert_eq!(q[1].1, "b c");
        assert_eq!(q[2], ("flag".into(), String::new()));
        assert_eq!(q[3].1, "%zz");
    }

    fn start(cfg: ServerConfig) -> ServerHandle {
        let l = bind_in_range("127.0.0.1", 41702..=41719).unwrap();
        let h: Arc<dyn Handler> = Arc::new(|r: &Request| match r.path.as_str() {
            "/echo" => Response::new(200, "application/octet-stream", r.body.clone()),
            "/panic" => std::panic::panic_any("boom"),
            "/big" => Response::new(200, "text/plain", vec![b'x'; 3000]),
            _ => Response::text(404, "nope"),
        });
        serve(l, h, cfg).unwrap()
    }

    fn raw(addr: SocketAddr, req: &[u8]) -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let _ = s.write_all(req);
        let mut out = Vec::new();
        let _ = s.read_to_end(&mut out);
        String::from_utf8_lossy(&out).into_owned()
    }

    fn status(resp: &str) -> &str {
        resp.split(' ').nth(1).unwrap_or("")
    }

    #[test]
    fn serves_and_rejects_bad_requests() {
        let cfg = ServerConfig {
            max_body: 100,
            max_head: 512,
            ..ServerConfig::default()
        };
        let srv = start(cfg);
        let a = srv.addr();
        let host = format!("Host: 127.0.0.1:{}\r\n", a.port());
        let ok = raw(
            a,
            format!("POST /echo HTTP/1.1\r\n{host}Content-Length: 5\r\n\r\nhello").as_bytes(),
        );
        assert_eq!(status(&ok), "200");
        assert!(ok.ends_with("hello"));
        assert_eq!(
            status(&raw(a, format!("GET /x HTTP/1.1\r\n{host}\r\n").as_bytes())),
            "404"
        );
        assert_eq!(
            status(&raw(
                a,
                format!("GET /panic HTTP/1.1\r\n{host}\r\n").as_bytes()
            )),
            "500"
        );
        assert_eq!(
            status(&raw(a, b"GET /x HTTP/1.1\r\nHost: evil.example\r\n\r\n")),
            "421"
        );
        let cross = format!(
            "POST /echo HTTP/1.1\r\n{host}Origin: http://evil.example\r\nContent-Length: 0\r\n\r\n"
        );
        assert_eq!(status(&raw(a, cross.as_bytes())), "403");
        let same = format!(
            "POST /echo HTTP/1.1\r\n{host}Origin: http://127.0.0.1:{}\r\nContent-Length: 0\r\n\r\n",
            a.port()
        );
        assert_eq!(status(&raw(a, same.as_bytes())), "200");
        assert_eq!(
            status(&raw(
                a,
                format!("POST /echo HTTP/1.1\r\n{host}Content-Length: 101\r\n\r\n").as_bytes()
            )),
            "413"
        );
        assert_eq!(
            status(&raw(
                a,
                format!("POST /echo HTTP/1.1\r\n{host}Transfer-Encoding: chunked\r\n\r\n")
                    .as_bytes()
            )),
            "501"
        );
        assert_eq!(
            status(&raw(
                a,
                format!(
                    "POST /echo HTTP/1.1\r\n{host}Content-Length: 1\r\nContent-Length: 1\r\n\r\nx"
                )
                .as_bytes()
            )),
            "400"
        );
        assert_eq!(
            status(&raw(
                a,
                format!("POST /echo HTTP/1.1\r\n{host}Content-Length: -1\r\n\r\n").as_bytes()
            )),
            "400"
        );
        assert_eq!(
            status(&raw(
                a,
                format!("DELETE /x HTTP/1.1\r\n{host}\r\n").as_bytes()
            )),
            "405"
        );
        assert_eq!(status(&raw(a, b"garbage\r\n\r\n")), "400");
        assert_eq!(
            status(&raw(a, b"GET /x HTTP/9.9\r\nHost: 127.0.0.1\r\n\r\n")),
            "505"
        );
        let long = format!("GET /{} HTTP/1.1\r\n{host}\r\n", "a".repeat(2000));
        assert_eq!(status(&raw(a, long.as_bytes())), "431");
        assert_eq!(raw(a, b""), "");
        srv.shutdown();
    }

    #[test]
    fn slow_clients_time_out_and_connections_are_capped() {
        let cfg = ServerConfig {
            request_timeout: Duration::from_millis(300),
            max_connections: 2,
            ..ServerConfig::default()
        };
        let srv = start(cfg);
        let a = srv.addr();
        // Two idle connections fill the cap; the third is refused immediately.
        let _a = TcpStream::connect(a).unwrap();
        let _b = TcpStream::connect(a).unwrap();
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(status(&raw(a, b"GET / HTTP/1.1\r\n\r\n")), "503");
        // A half-sent request is answered with 408 once the deadline passes.
        std::thread::sleep(Duration::from_millis(400));
        let mut s = TcpStream::connect(a).unwrap();
        s.write_all(b"GET / HTT").unwrap();
        s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut out = String::new();
        let _ = s.read_to_string(&mut out);
        assert_eq!(status(&out), "408");
        srv.shutdown();
    }

    #[test]
    fn the_client_reads_bodies_and_enforces_caps() {
        let srv = start(ServerConfig::default());
        let url = format!("http://127.0.0.1:{}/big", srv.addr().port());
        let r = get(&url, Duration::from_secs(5), 10_000).unwrap();
        assert_eq!((r.status, r.body.len()), (200, 3000));
        assert!(get(&url, Duration::from_secs(5), 100).is_err());
        let r = get(
            &format!("http://127.0.0.1:{}/none", srv.addr().port()),
            Duration::from_secs(5),
            100,
        )
        .unwrap();
        assert_eq!(r.status, 404);
        assert!(get("https://127.0.0.1/", Duration::from_secs(1), 10).is_err());
        assert!(get("http://127.0.0.1:1/", Duration::from_secs(1), 10).is_err());
        srv.shutdown();
    }

    #[test]
    fn the_client_handles_chunked_and_hostile_servers() {
        let serve_once = |payload: Vec<u8>| {
            let l = bind_in_range("127.0.0.1", 41702..=41719).unwrap();
            let port = l.local_addr().unwrap().port();
            std::thread::spawn(move || {
                if let Ok((mut s, _)) = l.accept() {
                    let mut buf = [0u8; 1024];
                    let _ = s.read(&mut buf);
                    let _ = s.write_all(&payload);
                }
            });
            format!("http://127.0.0.1:{port}/")
        };
        let mut ok = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
        ok.extend(chunked(&[b"hello ".to_vec(), b"world".to_vec()]));
        let r = get(&serve_once(ok), Duration::from_secs(3), 1000).unwrap();
        assert_eq!(r.body, b"hello world");
        let lie = b"HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nshort".to_vec();
        assert!(get(&serve_once(lie), Duration::from_secs(3), 1000).is_err());
        let endless = format!("HTTP/1.1 200 OK\r\n\r\n{}", "x".repeat(50_000)).into_bytes();
        assert!(get(&serve_once(endless), Duration::from_secs(3), 1000).is_err());
        assert!(
            get(
                &serve_once(b"not http at all".to_vec()),
                Duration::from_secs(3),
                1000
            )
            .is_err()
        );
    }
}
