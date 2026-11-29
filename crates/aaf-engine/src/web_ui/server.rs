//! Zero-dependency HTTP/1.1 + SSE server backed by `std::net::TcpListener`.
//!
//! Enforces bounded concurrency (`MAX_CONCURRENT_CONNS`), bounded header/body
//! sizes, socket timeouts, strict security headers, Host/Origin CSRF &
//! DNS-rebinding defenses, and clean non-blocking shutdown.

use std::collections::HashMap;
use std::io::{ErrorKind, Read};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::dispatch::handle_route;
use super::routes::{Route, match_route};
use super::sse::try_reserve_limit;
use super::{
    RequestSecurityContext, SecurityRejection, UiBackend, UiConfig, UiError, parse_query,
    validate_ui_config, verify_request_security, write_json_error,
};

pub const MAX_CONCURRENT_CONNS: usize = 32;
pub const MAX_HEADER_BYTES: usize = 16 * 1024;
pub const MAX_BODY_BYTES: usize = 64 * 1024;

const IO_TIMEOUT: Duration = Duration::from_secs(10);

pub(super) type ShutdownState = Arc<(Mutex<bool>, Condvar)>;

pub(super) fn is_shutdown(state: &ShutdownState) -> bool {
    *state.0.lock().unwrap_or_else(|e| e.into_inner())
}

pub(super) fn wait_for_shutdown(state: &ShutdownState, timeout: Duration) -> bool {
    let guard = state.0.lock().unwrap_or_else(|e| e.into_inner());
    let (guard, _) = state
        .1
        .wait_timeout_while(guard, timeout, |stopped| !*stopped)
        .unwrap_or_else(|e| e.into_inner());
    *guard
}

/// Running Web UI server handle supporting deterministic shutdown and join.
pub struct UiServerHandle {
    addr: SocketAddr,
    shutdown: ShutdownState,
    accept_thread: Option<JoinHandle<()>>,
}

impl UiServerHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Signals the accept loop and all active SSE streams to stop cleanly.
    pub fn shutdown(&self) {
        let changed = {
            let mut flag = self.shutdown.0.lock().unwrap_or_else(|e| e.into_inner());
            let prev = *flag;
            *flag = true;
            !prev
        };
        if changed {
            self.shutdown.1.notify_all();
            let wake = wake_addr(self.addr);
            let _ = TcpStream::connect_timeout(&wake, Duration::from_millis(200));
        }
    }

    /// Shuts down the listener and waits for the accept thread to exit.
    pub fn join(mut self) {
        self.shutdown();
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for UiServerHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Validates `cfg`, binds the TCP listener, and starts serving requests.
pub fn start_server(cfg: UiConfig, backend: Arc<dyn UiBackend>) -> Result<UiServerHandle, UiError> {
    validate_ui_config(&cfg)?;
    let listener = TcpListener::bind((cfg.host.as_str(), cfg.port))?;
    let addr = listener.local_addr()?;
    let shutdown: ShutdownState = Arc::new((Mutex::new(false), Condvar::new()));
    let active = Arc::new(AtomicUsize::new(0));
    let sse_active = Arc::new(AtomicUsize::new(0));
    let cfg = Arc::new(cfg);

    let accept_shutdown = Arc::clone(&shutdown);
    let accept_thread = thread::Builder::new()
        .name("aaf-web-ui-accept".to_string())
        .spawn(move || {
            accept_loop(
                listener,
                addr.port(),
                cfg,
                backend,
                accept_shutdown,
                active,
                sse_active,
            )
        })?;

    Ok(UiServerHandle {
        addr,
        shutdown,
        accept_thread: Some(accept_thread),
    })
}

fn wake_addr(bound: SocketAddr) -> SocketAddr {
    match bound.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bound.port())
        }
        IpAddr::V6(ip) if ip.is_unspecified() => {
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), bound.port())
        }
        _ => bound,
    }
}

fn accept_loop(
    listener: TcpListener,
    bound_port: u16,
    cfg: Arc<UiConfig>,
    backend: Arc<dyn UiBackend>,
    shutdown: ShutdownState,
    active: Arc<AtomicUsize>,
    sse_active: Arc<AtomicUsize>,
) {
    loop {
        let Ok((mut stream, _)) = listener.accept() else {
            if is_shutdown(&shutdown) {
                break;
            }
            thread::sleep(Duration::from_millis(20));
            continue;
        };
        if is_shutdown(&shutdown) {
            break;
        }
        let Some(guard) = try_reserve_limit(&active, MAX_CONCURRENT_CONNS) else {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(100)));
            let _ = write_json_error(&mut stream, 503, "server connection limit reached");
            continue;
        };
        let (cfg_c, backend_c, shutdown_c, sse_c) = (
            Arc::clone(&cfg),
            Arc::clone(&backend),
            Arc::clone(&shutdown),
            Arc::clone(&sse_active),
        );
        let _ = thread::Builder::new()
            .name("aaf-web-ui-conn".to_string())
            .spawn(move || {
                let _guard = guard;
                let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
                let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
                match read_http_request(&mut stream) {
                    Ok(req) => dispatch_request(
                        &mut stream,
                        bound_port,
                        &cfg_c,
                        backend_c.as_ref(),
                        &shutdown_c,
                        &sse_c,
                        &req,
                    ),
                    Err(ParseError::Closed) => {}
                    Err(ParseError::Status(code, msg)) => {
                        let _ = write_json_error(&mut stream, code, &msg);
                    }
                }
            });
    }
}

pub(super) struct HttpRequest {
    pub(super) method: String,
    pub(super) raw_path: String,
    pub(super) query: HashMap<String, String>,
    pub(super) headers: HashMap<String, String>,
    pub(super) body: Vec<u8>,
}

pub(super) enum ParseError {
    Status(u16, String),
    Closed,
}

fn parse_err(code: u16, msg: impl Into<String>) -> ParseError {
    ParseError::Status(code, msg.into())
}

fn read_chunk(
    stream: &mut TcpStream,
    buf: &mut [u8],
    empty_is_closed: bool,
    deadline: Instant,
) -> Result<usize, ParseError> {
    let remaining = deadline
        .checked_duration_since(Instant::now())
        .filter(|d| !d.is_zero())
        .ok_or_else(|| parse_err(408, "request timed out"))?;
    let _ = stream.set_read_timeout(Some(remaining));
    match stream.read(buf) {
        Ok(0) if empty_is_closed => Err(ParseError::Closed),
        Ok(0) => Err(parse_err(400, "truncated HTTP request")),
        Ok(n) => Ok(n),
        Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
            Err(parse_err(408, "request timed out"))
        }
        Err(_) => Err(ParseError::Closed),
    }
}

fn read_http_request(stream: &mut TcpStream) -> Result<HttpRequest, ParseError> {
    read_http_request_with_timeout(stream, IO_TIMEOUT)
}

pub(super) fn read_http_request_with_timeout(
    stream: &mut TcpStream,
    timeout: Duration,
) -> Result<HttpRequest, ParseError> {
    let deadline = Instant::now() + timeout;
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() >= MAX_HEADER_BYTES {
            return Err(parse_err(413, "headers exceed 16 KiB limit"));
        }
        let max_read = (MAX_HEADER_BYTES - buf.len()).min(chunk.len());
        let n = read_chunk(stream, &mut chunk[..max_read], buf.is_empty(), deadline)?;
        buf.extend_from_slice(&chunk[..n]);
    };

    let text = std::str::from_utf8(&buf[..header_end])
        .map_err(|_| parse_err(400, "non-UTF-8 HTTP headers"))?;
    let mut lines = text.split("\r\n");
    let req_line = lines
        .next()
        .ok_or_else(|| parse_err(400, "missing request line"))?;
    let mut parts = req_line.split_whitespace();
    let (Some(method), Some(target), Some(ver), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(parse_err(400, "malformed HTTP request line"));
    };
    if !ver.starts_with("HTTP/1.") {
        return Err(parse_err(400, "unsupported HTTP version"));
    }

    let mut headers = HashMap::new();
    for line in lines.filter(|l| !l.is_empty()) {
        let (k, v) = line
            .split_once(':')
            .ok_or_else(|| parse_err(400, "malformed header"))?;
        let key = k.trim().to_ascii_lowercase();
        if matches!(
            key.as_str(),
            "host" | "origin" | "authorization" | "content-length"
        ) && headers.contains_key(&key)
        {
            return Err(parse_err(400, format!("duplicate header: {key}")));
        }
        headers.insert(key, v.trim().to_string());
    }
    if headers
        .get("transfer-encoding")
        .is_some_and(|v| !v.is_empty())
    {
        return Err(parse_err(400, "chunked transfer-encoding unsupported"));
    }

    let content_len = match headers.get("content-length") {
        Some(raw) => raw
            .parse::<usize>()
            .map_err(|_| parse_err(400, "invalid Content-Length"))?,
        None => 0,
    };
    if content_len > MAX_BODY_BYTES {
        return Err(parse_err(413, "body exceeds 64 KiB limit"));
    }

    let mut body = Vec::with_capacity(content_len);
    let body_start = header_end + 4;
    if body_start < buf.len() {
        let take = (buf.len() - body_start).min(content_len);
        body.extend_from_slice(&buf[body_start..body_start + take]);
    }
    while body.len() < content_len {
        let need = (content_len - body.len()).min(chunk.len());
        let n = read_chunk(stream, &mut chunk[..need], false, deadline)?;
        body.extend_from_slice(&chunk[..n]);
    }

    let (raw_path, raw_query) = target.split_once('?').unwrap_or((target, ""));
    Ok(HttpRequest {
        method: method.to_string(),
        raw_path: raw_path.to_string(),
        query: parse_query(raw_query),
        headers,
        body,
    })
}

fn dispatch_request(
    stream: &mut TcpStream,
    bound_port: u16,
    cfg: &UiConfig,
    backend: &dyn UiBackend,
    shutdown: &ShutdownState,
    sse_active: &Arc<AtomicUsize>,
    req: &HttpRequest,
) {
    let route = match_route(&req.method, &req.raw_path);
    let accounts_refresh = matches!(route, Route::Accounts)
        && req
            .query
            .get("refresh")
            .is_some_and(|v| matches!(v.as_str(), "1" | "true" | "yes"));
    let sec_ctx = RequestSecurityContext {
        method: &req.method,
        path: &req.raw_path,
        host_header: req.headers.get("host").map(String::as_str),
        origin_header: req.headers.get("origin").map(String::as_str),
        auth_header: req.headers.get("authorization").map(String::as_str),
        query_token: req.query.get("token").map(String::as_str),
        require_auth: !matches!(
            route,
            Route::Index | Route::Studio | Route::Static(_) | Route::Health
        ),
        allow_query_token: matches!(route, Route::Events),
        // Note: `Route::SkillsMatch` is explicitly read-only (non-mutating) so
        // `--read-only` operators can still preview progressive skill matching.
        is_mutating: matches!(
            route,
            Route::ApproveCommit
                | Route::Action
                | Route::CreateTask
                | Route::MemoriesCreate
                | Route::MemoriesPruneApply
                | Route::MemoryUpdate(_)
                | Route::MemoryDelete(_)
        ) || accounts_refresh,
    };
    if let Err(rej) = verify_request_security(cfg, bound_port, &sec_ctx) {
        let (code, msg) = match rej {
            SecurityRejection::Unauthorized(m) => (401, m),
            SecurityRejection::Forbidden(m) => (403, m),
        };
        let _ = write_json_error(stream, code, &msg);
        return;
    }

    handle_route(stream, cfg, backend, shutdown, sse_active, req, route);
}
