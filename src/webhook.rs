// Webhook triggers over a plain TCP listener.
//
// Even an authenticated request only means "check now", and the git commit
// comparison stays the only thing that decides whether commands run. The body
// is read only to verify GitHub's HMAC signature; its JSON payload is never
// interpreted. Authentication keeps strangers from making the daemon ask git at
// all, and either method may carry its credential in the query string with no
// content type.

use crate::clientip::{self, IpNet};
use crate::sha256::HmacSha256;
use crate::wake::{self, Stop};
use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const MAX_HEAD: usize = 16 * 1024;
const MAX_BODY: usize = 25 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const SECRET_HEADER: &str = "x-webhook-secret";
const SIGNATURE_HEADER: &str = "x-hub-signature-256";

// The request line is parsed once so the method check, job lookup, query
// credential, and log line all read the same fields.
pub struct RequestLine<'a> {
    pub method: &'a str,
    pub target: &'a str,
}

impl<'a> RequestLine<'a> {
    pub fn parse(line: &'a str) -> Option<Self> {
        let mut parts = line.split_whitespace();
        let method = parts.next()?;
        let target = parts.next()?;
        Some(Self { method, target })
    }

    // The path selects the job, so the query and fragment never take part in
    // that decision and never reach the log.
    pub fn path(&self) -> &'a str {
        self.target.split(['?', '#']).next().unwrap_or("")
    }

    fn query(&self) -> Option<&'a str> {
        let before_fragment = self.target.split('#').next().unwrap_or("");
        let (_, query) = before_fragment.split_once('?')?;
        Some(query)
    }
}

// Returns the job id from "/hook/<id>" or "/<id>". None means the path names no job.
#[cfg(test)]
pub fn job_from_path(request_line: &str) -> Option<String> {
    let request = RequestLine::parse(request_line)?;
    job_from_request(&request)
}

fn job_from_request(request: &RequestLine<'_>) -> Option<String> {
    let path = request.path();
    let trimmed = path.trim_start_matches('/');
    let id = match trimmed.strip_prefix("hook/") {
        Some(rest) => rest,
        None => trimmed,
    };
    let trimmed = id.trim_matches('/');
    if trimmed.is_empty() || trimmed.contains('/') {
        return None;
    }
    Some(trimmed.to_string())
}

type Logger = Arc<dyn Fn(&str) + Send + Sync>;

// The descriptor behind a TcpListener, so it can be one of the fds in a poll().
// std keeps it to itself, and this is the only way to both accept the connection
// and sleep in the same thread without a crate.
fn listener_fd(listener: &TcpListener) -> std::io::Result<i32> {
    use std::os::unix::io::AsRawFd;
    let fd = listener.as_raw_fd();
    if fd < 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the listener has no descriptor",
        ));
    }
    Ok(fd)
}

pub fn serve(
    addr: &str,
    stop: Arc<Stop>,
    secret: String,
    trusted: Vec<IpNet>,
    on_hint: Arc<dyn Fn(&str) -> bool + Send + Sync>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    let log: Logger = Arc::new(|line: &str| eprintln!("{}", line));
    serve_listener(listener, addr, stop, secret, trusted, on_hint, log)
}

// Takes an already bound listener so tests can learn the port without racing
// another test for the same freed address. The logger is a parameter so tests
// can assert the exact console lines without capturing the process's stderr.
//
// The listener blocks in poll() on its own socket plus the stop pipe, so an idle
// daemon sleeps instead of waking 20 times a second to ask whether it was told
// to stop.
fn serve_listener(
    listener: TcpListener,
    addr: &str,
    stop: Arc<Stop>,
    secret: String,
    trusted: Vec<IpNet>,
    on_hint: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    log: Logger,
) -> std::io::Result<()> {
    let trusted = Arc::new(trusted);
    // Non-blocking so the accept after a ready poll can never block on a
    // connection that was reset between the two calls. The poll does the
    // waiting; accept only collects.
    listener.set_nonblocking(true)?;
    let listener_fd = listener_fd(&listener)?;
    let Some(wake_fd) = stop.wake_fd() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the listener needs a stop with a wake pipe",
        ));
    };
    eprintln!("hooksd: webhook listener on http://{} version={}", addr, crate::VERSION);
    loop {
        if stop.stopped() {
            return Ok(());
        }
        match wake::wait_any(&[listener_fd, wake_fd]) {
            Ok(0) => match listener.accept() {
                Ok((stream, peer)) => {
                    let on_hint = on_hint.clone();
                    let secret = secret.clone();
                    let trusted = trusted.clone();
                    let log = log.clone();
                    thread::spawn(move || {
                        let _ =
                            handle(stream, peer, secret, &trusted, on_hint.as_ref(), log.as_ref());
                    });
                }
                // Reported ready and then refused: a queued connection was reset
                // before accept, which is a client's problem, not ours.
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock
                        || e.kind() == std::io::ErrorKind::ConnectionAborted =>
                {
                    continue
                }
                Err(e) => {
                    // A descriptor problem repeats forever, so give it a pause
                    // rather than a spin. One connection failing is not one.
                    eprintln!("hooksd: webhook accept failed: {}", e);
                    // Back off after an accept error; not an idle wait.
                    std::thread::sleep(Duration::from_millis(200)); // allow-sleep-waits: backoff after accept error
                }
            },
            // The stop pipe: either a signal wrote a byte or stop() did.
            Ok(_) => {
                stop.stop();
                return Ok(());
            }
            Err(e) => {
                eprintln!("hooksd: webhook listener could not wait: {}", e);
                return Err(e);
            }
        }
    }
}

fn handle(
    mut stream: TcpStream,
    peer: SocketAddr,
    secret: String,
    trusted: &[IpNet],
    on_hint: &(dyn Fn(&str) -> bool + Send + Sync),
    log: &(dyn Fn(&str) + Send + Sync),
) -> std::io::Result<()> {
    if stream.set_read_timeout(Some(READ_TIMEOUT)).is_err() {
        return respond(
            stream,
            LogTarget::none(peer),
            log,
            Status::BadRequest,
            "incomplete request\n",
        );
    }
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    let header_end = loop {
        let read = match stream.read(&mut buffer) {
            Ok(0) | Err(_) => {
                return respond(
                    stream,
                    LogTarget::from_head(&head, peer, trusted),
                    log,
                    Status::BadRequest,
                    "incomplete request\n",
                );
            }
            Ok(read) => read,
        };
        head.extend_from_slice(&buffer[..read]);
        if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if head.len() > MAX_HEAD {
            return respond(
                stream,
                LogTarget::from_head(&head, peer, trusted),
                log,
                Status::HeadersTooLarge,
                "headers too large\n",
            );
        }
    };
    if header_end > MAX_HEAD {
        return respond(
            stream,
            LogTarget::from_head(&head, peer, trusted),
            log,
            Status::HeadersTooLarge,
            "headers too large\n",
        );
    }

    // Headers are parsed as text. The body is read only to verify GitHub's HMAC
    // signature, and its JSON payload is still ignored after authentication.
    let body_start = header_end + 4;
    let text = String::from_utf8_lossy(&head[..header_end]);
    let request = match RequestLine::parse(text.lines().next().unwrap_or("")) {
        Some(request) => request,
        None => {
            return respond(
                stream,
                LogTarget::none(peer),
                log,
                Status::BadRequest,
                "bad request line\n",
            );
        }
    };
    let target = LogTarget::from_request(&request, &text, peer, trusted);
    let is_post = request.method == "POST";
    if request.method != "GET" && !is_post {
        return respond(stream, target, log, Status::MethodNotAllowed, "method not allowed\n");
    }

    let shared_ok = shared_secret_ok(&text, &request, &secret);

    if !shared_ok {
        if secret.is_empty() || !is_post {
            return respond(stream, target, log, Status::Unauthorized, "unauthorized\n");
        }
        let Some(expected) = github_signature(&text) else {
            return respond(stream, target, log, Status::Unauthorized, "unauthorized\n");
        };
        let Some(length) = content_length(&text) else {
            return respond(stream, target, log, Status::BadRequest, "content-length required\n");
        };
        if length > MAX_BODY {
            return respond(stream, target, log, Status::PayloadTooLarge, "payload too large\n");
        }
        if header_value(&text, "expect")
            .map(|value| value.eq_ignore_ascii_case("100-continue"))
            .unwrap_or(false)
            && (stream.write_all(b"HTTP/1.1 100 Continue\r\n\r\n").is_err()
                || stream.flush().is_err())
        {
            return respond(stream, target, log, Status::BadRequest, "incomplete request\n");
        }

        let mut mac = HmacSha256::new(secret.as_bytes());
        let mut remaining = length;
        let prefix = &head[body_start..];
        let take = remaining.min(prefix.len());
        mac.update(&prefix[..take]);
        remaining -= take;
        while remaining > 0 {
            let want = remaining.min(buffer.len());
            let read = match stream.read(&mut buffer[..want]) {
                Ok(0) | Err(_) => {
                    return respond(stream, target, log, Status::BadRequest, "incomplete body\n");
                }
                Ok(read) => read,
            };
            mac.update(&buffer[..read]);
            remaining -= read;
        }
        if !constant_time_eq(&mac.finish(), &expected) {
            return respond(stream, target, log, Status::Unauthorized, "unauthorized\n");
        }
    }
    let id = match job_from_request(&request) {
        Some(id) => id,
        None => return respond(stream, target, log, Status::NotFound, "no job in the path\n"),
    };
    if on_hint(&id) {
        respond(stream, target, log, Status::Accepted, "checking\n")
    } else {
        respond(stream, target, log, Status::NotFound, "unknown job\n")
    }
}

// Header names are case-insensitive. Values are trimmed of surrounding spaces
// and tabs, as HTTP allows.
fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case(name) {
            Some(value.trim())
        } else {
            None
        }
    })
}

// Any one matching credential authenticates. Each candidate is compared in
// constant time so a wrong guess does not reveal how many bytes matched.
fn shared_secret_ok(head: &str, request: &RequestLine<'_>, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let expected = secret.as_bytes();
    if header_value(head, SECRET_HEADER)
        .map(|value| constant_time_eq(value.as_bytes(), expected))
        .unwrap_or(false)
    {
        return true;
    }
    if let Some(auth) = header_value(head, "authorization") {
        if let Some((scheme, token)) = auth.split_once(' ') {
            if scheme.eq_ignore_ascii_case("bearer")
                && constant_time_eq(token.trim().as_bytes(), expected)
            {
                return true;
            }
        }
    }
    query_secrets(request).iter().any(|value| constant_time_eq(value.as_slice(), expected))
}

// Candidate secrets from the URL query. A request may carry several `k`
// values; any matching one authenticates.
fn query_secrets(request: &RequestLine<'_>) -> Vec<Vec<u8>> {
    let Some(query) = request.query() else {
        return Vec::new();
    };
    query
        .split('&')
        .filter_map(|pair| {
            let (name, value) = pair.split_once('=')?;
            if name == "k" {
                percent_decode(value)
            } else {
                None
            }
        })
        .collect()
}

// Decodes percent escapes to bytes. `+` stays `+` because this is a query
// parameter, not a form-encoded body, and a secret containing `+` must work
// whether it was sent literally or as %2B.
fn percent_decode(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hi = hex_nibble(*bytes.get(index + 1)?)?;
            let lo = hex_nibble(*bytes.get(index + 2)?)?;
            out.push((hi << 4) | lo);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    Some(out)
}

fn content_length(head: &str) -> Option<usize> {
    header_value(head, "content-length")?.parse().ok()
}

// GitHub signs the raw body with HMAC-SHA256 and sends "sha256=<hex>".
fn github_signature(head: &str) -> Option<[u8; 32]> {
    let value = header_value(head, SIGNATURE_HEADER)?;
    let (scheme, encoded) = value.split_once('=')?;
    if !scheme.eq_ignore_ascii_case("sha256") || encoded.len() != 64 {
        return None;
    }
    let bytes = encoded.as_bytes();
    let mut out = [0u8; 32];
    for index in 0..32 {
        let hi = hex_nibble(bytes[index * 2])?;
        let lo = hex_nibble(bytes[index * 2 + 1])?;
        out[index] = (hi << 4) | lo;
    }
    Some(out)
}

fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

// One log line per response, built from the method and query-free path. Control
// characters are replaced because a crafted request line must not be able to
// forge extra journal lines. The client address is an IpAddr, so it cannot carry
// one, and it comes from a forwarding header only when the peer is trusted.
struct LogTarget {
    client: IpAddr,
    peer: SocketAddr,
    method: String,
    path: String,
}

impl LogTarget {
    fn none(peer: SocketAddr) -> Self {
        Self { client: peer.ip(), peer, method: "-".to_string(), path: "-".to_string() }
    }

    fn from_head(head: &[u8], peer: SocketAddr, trusted: &[IpNet]) -> Self {
        let text = String::from_utf8_lossy(head);
        let first_line = text.lines().next().unwrap_or("");
        match RequestLine::parse(first_line) {
            Some(request) => Self::from_request(&request, &text, peer, trusted),
            None => Self::none(peer),
        }
    }

    fn from_request(
        request: &RequestLine<'_>,
        head: &str,
        peer: SocketAddr,
        trusted: &[IpNet],
    ) -> Self {
        Self {
            client: clientip::resolve(
                peer.ip(),
                trusted,
                header_value(head, "x-forwarded-for"),
                header_value(head, "x-real-ip"),
            ),
            peer,
            method: sanitize_field(request.method),
            path: sanitize_field(request.path()),
        }
    }

    // The peer is named too when it differs from the client, so a wrong
    // trusted-proxy setting is visible instead of silently replaced.
    fn address(&self) -> String {
        if self.client == clientip::canonical(self.peer.ip()) {
            self.peer.to_string()
        } else {
            format!("{} (peer {})", self.client, self.peer)
        }
    }
}

fn sanitize_field(value: &str) -> String {
    // A malformed request line can put the query in the method token, so both
    // fields are stripped before logging, not just the path.
    value
        .split(['?', '#'])
        .next()
        .unwrap_or("")
        .chars()
        .map(|c| if c.is_control() { '?' } else { c })
        .collect()
}

fn respond(
    mut stream: TcpStream,
    target: LogTarget,
    log: &(dyn Fn(&str) + Send + Sync),
    status: Status,
    body: &str,
) -> std::io::Result<()> {
    let reason = status.reason();
    let code = status.code();
    log(&format!(
        "hooksd: webhook request from {}: {} {} -> {} {}",
        target.address(),
        target.method,
        target.path,
        code,
        reason
    ));
    let response = format!(
        "HTTP/1.1 {} {}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        code,
        reason,
        body.len(),
        body
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

// The statuses this endpoint can answer. A status that is not a variant here
// cannot be written, so the wire format and the documented set are one list
// rather than two that agree today.
//
// They did not agree once: the 415 branch and its reason phrase were deleted,
// the verification skill went on saying "415 for a non-JSON content type" for a
// release, and a verifier following it would have asserted on an answer the
// program no longer gives.
//
// Adding a variant means adding it to the manual's section on webhooks; the
// test below asserts that every variant is reachable, which is the part that
// catches a status kept in the table after its branch went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    // The hint landed. Whether the job does anything is still the commit
    // comparison's decision, which is why this is not 200.
    Accepted,
    BadRequest,
    Unauthorized,
    NotFound,
    MethodNotAllowed,
    PayloadTooLarge,
    HeadersTooLarge,
}

// The numbers and reason phrases this endpoint can answer, one constant per
// status so check/doc-drift.sh compares the manual against the same values the
// wire response is built from.
pub const CODE_ACCEPTED: u16 = 202;
pub const CODE_BAD_REQUEST: u16 = 400;
pub const CODE_UNAUTHORIZED: u16 = 401;
pub const CODE_NOT_FOUND: u16 = 404;
pub const CODE_METHOD_NOT_ALLOWED: u16 = 405;
pub const CODE_PAYLOAD_TOO_LARGE: u16 = 413;
pub const CODE_HEADERS_TOO_LARGE: u16 = 431;
pub const REASON_ACCEPTED: &str = "Accepted";
pub const REASON_BAD_REQUEST: &str = "Bad Request";
pub const REASON_UNAUTHORIZED: &str = "Unauthorized";
pub const REASON_NOT_FOUND: &str = "Not Found";
pub const REASON_METHOD_NOT_ALLOWED: &str = "Method Not Allowed";
pub const REASON_PAYLOAD_TOO_LARGE: &str = "Payload Too Large";
pub const REASON_HEADERS_TOO_LARGE: &str = "Request Header Fields Too Large";

impl Status {
    pub fn code(self) -> u16 {
        match self {
            Status::Accepted => CODE_ACCEPTED,
            Status::BadRequest => CODE_BAD_REQUEST,
            Status::Unauthorized => CODE_UNAUTHORIZED,
            Status::NotFound => CODE_NOT_FOUND,
            Status::MethodNotAllowed => CODE_METHOD_NOT_ALLOWED,
            Status::PayloadTooLarge => CODE_PAYLOAD_TOO_LARGE,
            Status::HeadersTooLarge => CODE_HEADERS_TOO_LARGE,
        }
    }

    pub fn reason(self) -> &'static str {
        match self {
            Status::Accepted => REASON_ACCEPTED,
            Status::BadRequest => REASON_BAD_REQUEST,
            Status::Unauthorized => REASON_UNAUTHORIZED,
            Status::NotFound => REASON_NOT_FOUND,
            Status::MethodNotAllowed => REASON_METHOD_NOT_ALLOWED,
            Status::PayloadTooLarge => REASON_PAYLOAD_TOO_LARGE,
            Status::HeadersTooLarge => REASON_HEADERS_TOO_LARGE,
        }
    }

    // Every status, for the test that proves each one is reachable.
    #[cfg(test)]
    pub const ALL: [Status; 7] = [
        Status::Accepted,
        Status::BadRequest,
        Status::Unauthorized,
        Status::NotFound,
        Status::MethodNotAllowed,
        Status::PayloadTooLarge,
        Status::HeadersTooLarge,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cret-token";

    fn start_server(
        secret: &str,
        hint: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> (u16, Arc<Stop>, thread::JoinHandle<std::io::Result<()>>) {
        let log: Logger = Arc::new(|_: &str| {});
        start_server_with_log(secret, hint, log)
    }

    fn start_server_with_log(
        secret: &str,
        hint: Arc<dyn Fn(&str) -> bool + Send + Sync>,
        log: Logger,
    ) -> (u16, Arc<Stop>, thread::JoinHandle<std::io::Result<()>>) {
        start_server_with_trust(secret, clientip::loopback(), hint, log)
    }

    fn start_server_with_trust(
        secret: &str,
        trusted: Vec<IpNet>,
        hint: Arc<dyn Fn(&str) -> bool + Send + Sync>,
        log: Logger,
    ) -> (u16, Arc<Stop>, thread::JoinHandle<std::io::Result<()>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let addr = format!("127.0.0.1:{}", port);
        let stop = Stop::with_wake().expect("wake pipe");
        let stop_for_server = stop.clone();
        let secret = secret.to_string();
        let server = thread::spawn(move || {
            serve_listener(listener, &addr, stop_for_server, secret, trusted, hint, log)
        });
        (port, stop, server)
    }

    fn send_request(port: u16, request: &str, close_write: bool) -> String {
        let mut response = String::new();
        for _ in 0..100 {
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                stream.write_all(request.as_bytes()).expect("write");
                if close_write {
                    let _ = stream.shutdown(std::net::Shutdown::Write);
                }
                let _ = stream.read_to_string(&mut response);
                return response;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("could not connect to test server");
    }

    fn send(port: u16, request: &str) -> String {
        send_request(port, request, false)
    }

    fn logger() -> (Logger, Arc<std::sync::Mutex<Vec<String>>>) {
        let lines = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let lines_for_log = lines.clone();
        let log: Logger = Arc::new(move |line: &str| {
            lines_for_log.lock().expect("lock").push(line.to_string());
        });
        (log, lines)
    }

    fn valid_request(path: &str) -> String {
        format!(
            "POST {} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\nx-webhook-secret: {}\r\ncontent-length: 2\r\n\r\n{{}}",
            path, SECRET
        )
    }

    #[test]
    fn reads_the_id_from_the_hook_form() {
        assert_eq!(job_from_path("POST /hook/site HTTP/1.1").as_deref(), Some("site"));
        assert_eq!(job_from_path("GET /hook/site HTTP/1.1").as_deref(), Some("site"));
    }

    #[test]
    fn reads_the_id_from_the_short_form() {
        assert_eq!(job_from_path("POST /site HTTP/1.1").as_deref(), Some("site"));
    }

    #[test]
    fn ignores_query_strings_and_fragments() {
        assert_eq!(job_from_path("POST /hook/site?x=1 HTTP/1.1").as_deref(), Some("site"));
        assert_eq!(job_from_path("POST /hook/site#top HTTP/1.1").as_deref(), Some("site"));
    }

    #[test]
    fn rejects_paths_without_a_job() {
        assert_eq!(job_from_path("GET / HTTP/1.1"), None);
        assert_eq!(job_from_path("GET /hook/ HTTP/1.1"), None);
        assert_eq!(job_from_path("GET /hook/a/b HTTP/1.1"), None);
        assert_eq!(job_from_path("garbage"), None);
    }

    #[test]
    fn request_line_splits_method_target_path_and_query() {
        let line = RequestLine::parse("GET /hook/site?k=abc#frag HTTP/1.1").expect("parse");
        assert_eq!(line.method, "GET");
        assert_eq!(line.target, "/hook/site?k=abc#frag");
        assert_eq!(line.path(), "/hook/site");
        assert_eq!(line.query(), Some("k=abc"));
        assert!(RequestLine::parse("GET").is_none());
        assert!(RequestLine::parse("").is_none());
    }

    #[test]
    fn a_fragment_before_a_question_mark_is_not_a_query() {
        let line = RequestLine::parse("GET /hook/site#frag?k=abc HTTP/1.1").expect("parse");
        assert_eq!(line.path(), "/hook/site");
        assert_eq!(line.query(), None);
    }

    #[test]
    fn extracts_query_secrets_from_any_parameter_position() {
        let line = RequestLine::parse("GET /hook/site?x=1&k=one&k=two HTTP/1.1").expect("parse");
        assert_eq!(query_secrets(&line), vec![b"one".to_vec(), b"two".to_vec()]);

        let other_name = RequestLine::parse("GET /hook/site?kk=secret HTTP/1.1").expect("parse");
        assert!(query_secrets(&other_name).is_empty());

        let no_query = RequestLine::parse("GET /hook/site HTTP/1.1").expect("parse");
        assert!(query_secrets(&no_query).is_empty());

        let fragment = RequestLine::parse("GET /hook/site?k=abc#tail HTTP/1.1").expect("parse");
        assert_eq!(query_secrets(&fragment), vec![b"abc".to_vec()]);

        let no_value = RequestLine::parse("GET /hook/site?k HTTP/1.1").expect("parse");
        assert!(query_secrets(&no_value).is_empty());
    }

    #[test]
    fn percent_decodes_query_values_but_keeps_plus_literal() {
        assert_eq!(percent_decode("s3cret%2Dtoken"), Some(b"s3cret-token".to_vec()));
        assert_eq!(percent_decode("a+b"), Some(b"a+b".to_vec()));
        assert_eq!(percent_decode("a%2Bb"), Some(b"a+b".to_vec()));
        assert_eq!(percent_decode("a%20b"), Some(b"a b".to_vec()));
        assert_eq!(percent_decode("%73%65%63"), Some(b"sec".to_vec()));
        assert_eq!(percent_decode("bad%2"), None);
        assert_eq!(percent_decode("bad%zz"), None);
        assert_eq!(percent_decode(""), Some(Vec::new()));
    }

    #[test]
    fn logged_targets_drop_the_query_and_sanitize_control_characters() {
        let peer = SocketAddr::from(([127, 0, 0, 1], 52000));
        let trust = clientip::loopback();
        let partial = LogTarget::from_head(b"GET /hook/site?k=SECRET", peer, &trust);
        assert_eq!(partial.method, "GET");
        assert_eq!(partial.path, "/hook/site");

        let control = LogTarget::from_head(b"GET /hook/\x1b[31msite HTTP/1.1\r\n", peer, &trust);
        assert_eq!(control.path, "/hook/?[31msite");
        assert!(!control.path.chars().any(|c| c.is_control()));

        let malformed = LogTarget::from_head(b"GET/hook/site?k=SECRET HTTP/1.1\r\n", peer, &trust);
        assert_eq!(malformed.method, "GET/hook/site");
        assert!(!malformed.method.contains("SECRET"));

        let newline = LogTarget::from_head(b"GET /hook/site HTTP/1.1\r\nfake", peer, &trust);
        assert_eq!(newline.method, "GET");
        assert_eq!(newline.path, "/hook/site");

        let none = LogTarget::from_head(b"", peer, &trust);
        assert_eq!((none.method.as_str(), none.path.as_str()), ("-", "-"));
    }

    #[test]
    fn delivers_a_hint_to_the_matching_job() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |id: &str| {
            seen_for_hint.lock().expect("lock").push(id.to_string());
            id == "site"
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let response = send(port, &valid_request("/hook/site"));
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        let not_found = send(port, &valid_request("/hook/nope"));
        assert!(not_found.starts_with("HTTP/1.1 404"), "{}", not_found);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(
            seen.lock().expect("lock").as_slice(),
            &["site".to_string(), "nope".to_string()]
        );
    }

    #[test]
    fn rejects_a_missing_or_wrong_secret() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |_| {
            *seen_for_hint.lock().expect("lock") += 1;
            true
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let missing = send(
            port,
            "POST /hook/site HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n\r\n",
        );
        assert!(missing.starts_with("HTTP/1.1 401"), "{}", missing);

        let wrong = send(
            port,
            "POST /hook/site HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\nx-webhook-secret: nope\r\n\r\n",
        );
        assert!(wrong.starts_with("HTTP/1.1 401"), "{}", wrong);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 0, "unauthorized requests must not trigger a job");
    }

    #[test]
    fn accepts_a_post_without_a_json_content_type() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |_| {
            *seen_for_hint.lock().expect("lock") += 1;
            true
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let plain = send(
            port,
            &format!(
                "POST /hook/site HTTP/1.1\r\nhost: x\r\ncontent-type: text/plain\r\nx-webhook-secret: {}\r\n\r\n",
                SECRET
            ),
        );
        assert!(plain.starts_with("HTTP/1.1 202"), "{}", plain);

        let missing = send(
            port,
            &format!("POST /hook/site HTTP/1.1\r\nhost: x\r\nx-webhook-secret: {}\r\n\r\n", SECRET),
        );
        assert!(missing.starts_with("HTTP/1.1 202"), "{}", missing);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 2);
    }

    fn github_request(path: &str, body: &str, signature: &str) -> String {
        format!(
            "POST {} HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\nx-hub-signature-256: {}\r\ncontent-length: {}\r\n\r\n{}",
            path,
            signature,
            body.len(),
            body
        )
    }

    #[test]
    fn accepts_a_github_signature_over_the_body() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |id: &str| {
            *seen_for_hint.lock().expect("lock") += 1;
            id == "site"
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let body = r#"{"zen":"Keep it logically awesome."}"#;
        let signature = "sha256=c668be75df0875322f55152185fadce9336a1a2eb9f4f03ce2c60ca068fc635b";
        let response = send(port, &github_request("/hook/site", body, signature));
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 1);
    }

    #[test]
    fn rejects_a_github_signature_that_does_not_match_the_body() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |_| {
            *seen_for_hint.lock().expect("lock") += 1;
            true
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let body = r#"{"zen":"Keep it logically awesome."}"#;
        let signature = "sha256=c668be75df0875322f55152185fadce9336a1a2eb9f4f03ce2c60ca068fc635b";
        let tampered = r#"{"zen":"Keep it logically evil."}"#;
        let response = send(port, &github_request("/hook/site", tampered, signature));
        assert!(response.starts_with("HTTP/1.1 401"), "{}", response);

        let wrong_key = "sha256=0000000000000000000000000000000000000000000000000000000000000000";
        let response = send(port, &github_request("/hook/site", body, wrong_key));
        assert!(response.starts_with("HTTP/1.1 401"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 0);
    }

    #[test]
    fn streams_a_github_body_split_across_reads() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (port, stop, server) = start_server(SECRET, hint);
        let body = "x".repeat(3000);
        let mut mac = crate::sha256::HmacSha256::new(SECRET.as_bytes());
        mac.update(body.as_bytes());
        let digest: String = mac.finish().iter().map(|b| format!("{:02x}", b)).collect();
        let request = github_request("/hook/site", &body, &format!("sha256={}", digest));
        let response = send(port, &request);
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);
        stop.stop();
        server.join().expect("join").expect("serve");
    }

    #[test]
    fn a_github_request_needs_no_json_content_type() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|_| true);
        let (port, stop, server) = start_server(SECRET, hint);
        let body = r#"{"zen":"Keep it logically awesome."}"#;
        let request = format!(
            "POST /hook/site HTTP/1.1\r\nhost: x\r\nx-hub-signature-256: sha256=c668be75df0875322f55152185fadce9336a1a2eb9f4f03ce2c60ca068fc635b\r\ncontent-length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let response = send(port, &request);
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);
        stop.stop();
        server.join().expect("join").expect("serve");
    }

    #[test]
    fn accepts_the_secret_as_a_bearer_token() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (port, stop, server) = start_server(SECRET, hint);
        let request = format!(
            "POST /hook/site HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\nauthorization: Bearer {}\r\n\r\n",
            SECRET
        );
        let response = send(port, &request);
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);
        stop.stop();
        server.join().expect("join").expect("serve");
    }

    #[test]
    fn a_get_with_the_query_secret_and_no_content_type_triggers_the_job() {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |id: &str| {
            seen_for_hint.lock().expect("lock").push(id.to_string());
            id == "site"
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let response =
            send(port, &format!("GET /hook/site?k={} HTTP/1.1\r\nhost: x\r\n\r\n", SECRET));
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(seen.lock().expect("lock").as_slice(), &["site".to_string()]);
    }

    #[test]
    fn a_get_with_a_header_secret_needs_no_content_type() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |id: &str| {
            if id == "site" {
                *seen_for_hint.lock().expect("lock") += 1;
            }
            id == "site"
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let by_header = send(
            port,
            &format!("GET /hook/site HTTP/1.1\r\nhost: x\r\nx-webhook-secret: {}\r\n\r\n", SECRET),
        );
        assert!(by_header.starts_with("HTTP/1.1 202"), "{}", by_header);

        let by_bearer = send(
            port,
            &format!(
                "GET /hook/site HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {}\r\n\r\n",
                SECRET
            ),
        );
        assert!(by_bearer.starts_with("HTTP/1.1 202"), "{}", by_bearer);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 2);
    }

    #[test]
    fn a_post_with_the_query_secret_triggers_the_job() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |id: &str| {
            if id == "site" {
                *seen_for_hint.lock().expect("lock") += 1;
            }
            id == "site"
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let response =
            send(port, &format!("POST /hook/site?k={} HTTP/1.1\r\nhost: x\r\n\r\n", SECRET));
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 1);
    }

    #[test]
    fn any_one_matching_credential_authenticates() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (port, stop, server) = start_server(SECRET, hint);

        let wrong_header_right_query = send(
            port,
            &format!(
                "GET /hook/site?k={} HTTP/1.1\r\nhost: x\r\nx-webhook-secret: nope\r\n\r\n",
                SECRET
            ),
        );
        assert!(
            wrong_header_right_query.starts_with("HTTP/1.1 202"),
            "{}",
            wrong_header_right_query
        );

        let wrong_query_right_header = send(
            port,
            &format!(
                "GET /hook/site?k=nope HTTP/1.1\r\nhost: x\r\nx-webhook-secret: {}\r\n\r\n",
                SECRET
            ),
        );
        assert!(
            wrong_query_right_header.starts_with("HTTP/1.1 202"),
            "{}",
            wrong_query_right_header
        );

        stop.stop();
        server.join().expect("join").expect("serve");
    }

    #[test]
    fn rejects_a_missing_or_wrong_query_secret() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |_| {
            *seen_for_hint.lock().expect("lock") += 1;
            true
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let missing = send(port, "GET /hook/site HTTP/1.1\r\nhost: x\r\n\r\n");
        assert!(missing.starts_with("HTTP/1.1 401"), "{}", missing);

        let wrong = send(port, "GET /hook/site?k=nope HTTP/1.1\r\nhost: x\r\n\r\n");
        assert!(wrong.starts_with("HTTP/1.1 401"), "{}", wrong);

        let wrong_param =
            send(port, &format!("GET /hook/site?x={} HTTP/1.1\r\nhost: x\r\n\r\n", SECRET));
        assert!(wrong_param.starts_with("HTTP/1.1 401"), "{}", wrong_param);

        let wrong_post = send(
            port,
            "POST /hook/site?k=nope HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\ncontent-length: 2\r\n\r\n{}",
        );
        assert!(wrong_post.starts_with("HTTP/1.1 401"), "{}", wrong_post);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 0, "unauthorized requests must not trigger a job");
    }

    #[test]
    fn accepts_a_percent_encoded_query_secret() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (port, stop, server) = start_server(SECRET, hint);

        // s3cret-token with the hyphen percent-encoded.
        let response = send(port, "GET /hook/site?k=s3cret%2Dtoken HTTP/1.1\r\nhost: x\r\n\r\n");
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
    }

    #[test]
    fn accepts_a_literal_plus_in_the_query_secret() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (port, stop, server) = start_server("a+b", hint);

        let literal = send(port, "GET /hook/site?k=a+b HTTP/1.1\r\nhost: x\r\n\r\n");
        assert!(literal.starts_with("HTTP/1.1 202"), "{}", literal);

        let encoded = send(port, "GET /hook/site?k=a%2Bb HTTP/1.1\r\nhost: x\r\n\r\n");
        assert!(encoded.starts_with("HTTP/1.1 202"), "{}", encoded);

        let space = send(port, "GET /hook/site?k=a%20b HTTP/1.1\r\nhost: x\r\n\r\n");
        assert!(space.starts_with("HTTP/1.1 401"), "{}", space);

        stop.stop();
        server.join().expect("join").expect("serve");
    }

    #[test]
    fn a_post_with_a_query_secret_needs_no_content_type() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |_| {
            *seen_for_hint.lock().expect("lock") += 1;
            true
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let response = send(
            port,
            &format!(
                "POST /hook/site?k={} HTTP/1.1\r\nhost: x\r\ncontent-type: text/plain\r\n\r\n",
                SECRET
            ),
        );
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 1);
    }

    #[test]
    fn rejects_unsupported_methods_with_405() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |_| {
            *seen_for_hint.lock().expect("lock") += 1;
            true
        });
        let (port, stop, server) = start_server(SECRET, hint);

        let put = send(
            port,
            &format!("PUT /hook/site HTTP/1.1\r\nhost: x\r\nx-webhook-secret: {}\r\n\r\n", SECRET),
        );
        assert!(put.starts_with("HTTP/1.1 405"), "{}", put);

        let delete =
            send(port, &format!("DELETE /hook/site?k={} HTTP/1.1\r\nhost: x\r\n\r\n", SECRET));
        assert!(delete.starts_with("HTTP/1.1 405"), "{}", delete);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 0, "unsupported methods must not trigger a job");
    }

    #[test]
    fn logs_each_request_without_the_query_string_or_secret() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (log, lines) = logger();
        let (port, stop, server) = start_server_with_log(SECRET, hint, log);

        let ok = send(port, &format!("GET /hook/site?k={} HTTP/1.1\r\nhost: x\r\n\r\n", SECRET));
        assert!(ok.starts_with("HTTP/1.1 202"), "{}", ok);

        let denied = send(
            port,
            "POST /hook/site?k=query-secret-value HTTP/1.1\r\nhost: x\r\ncontent-type: application/json\r\n\r\n",
        );
        assert!(denied.starts_with("HTTP/1.1 401"), "{}", denied);

        stop.stop();
        server.join().expect("join").expect("serve");
        let lines = lines.lock().expect("lock");
        assert_eq!(lines.len(), 2, "{:?}", lines);
        assert!(lines[0].starts_with("hooksd: webhook request from 127.0.0.1:"), "{}", lines[0]);
        assert!(lines[0].contains("GET /hook/site -> 202 Accepted"), "{}", lines[0]);
        assert!(lines[1].contains("POST /hook/site -> 401 Unauthorized"), "{}", lines[1]);
        for line in lines.iter() {
            assert!(!line.contains(SECRET), "{}", line);
            assert!(!line.contains("query-secret-value"), "{}", line);
            assert!(!line.contains('?'), "{}", line);
        }
    }

    #[test]
    fn a_loopback_proxy_logs_the_forwarded_client_and_keeps_the_peer_visible() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (log, lines) = logger();
        let (port, stop, server) = start_server_with_trust(SECRET, clientip::loopback(), hint, log);

        let response = send(
            port,
            &format!(
                "GET /hook/site?k={} HTTP/1.1\r\nhost: x\r\nx-forwarded-for: 203.0.113.5, 10.0.0.1\r\n\r\n",
                SECRET
            ),
        );
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
        let lines = lines.lock().expect("lock");
        assert_eq!(lines.len(), 1, "{:?}", lines);
        assert!(
            lines[0].starts_with("hooksd: webhook request from 10.0.0.1 (peer 127.0.0.1:"),
            "{}",
            lines[0]
        );
        assert!(lines[0].contains("GET /hook/site -> 202 Accepted"), "{}", lines[0]);
        assert!(!lines[0].contains(SECRET), "{}", lines[0]);
    }

    #[test]
    fn a_trusted_proxy_with_only_x_real_ip_logs_that_address() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (log, lines) = logger();
        let (port, stop, server) = start_server_with_trust(SECRET, clientip::loopback(), hint, log);

        let response = send(
            port,
            &format!(
                "GET /hook/site?k={} HTTP/1.1\r\nhost: x\r\nx-real-ip: 203.0.113.9\r\n\r\n",
                SECRET
            ),
        );
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
        let lines = lines.lock().expect("lock");
        assert!(
            lines[0].starts_with("hooksd: webhook request from 203.0.113.9 (peer 127.0.0.1:"),
            "{}",
            lines[0]
        );
    }

    #[test]
    fn a_peer_outside_the_trusted_list_cannot_spoof_the_logged_address() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (log, lines) = logger();
        let (port, stop, server) = start_server_with_trust(SECRET, Vec::new(), hint, log);

        let response = send(
            port,
            &format!(
                "GET /hook/site?k={} HTTP/1.1\r\nhost: x\r\nx-forwarded-for: 203.0.113.5\r\nx-real-ip: 203.0.113.6\r\n\r\n",
                SECRET
            ),
        );
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        stop.stop();
        server.join().expect("join").expect("serve");
        let lines = lines.lock().expect("lock");
        assert!(lines[0].starts_with("hooksd: webhook request from 127.0.0.1:"), "{}", lines[0]);
        assert!(!lines[0].contains("203.0.113"), "{}", lines[0]);
        assert!(!lines[0].contains("peer"), "{}", lines[0]);
    }

    #[test]
    fn a_forwarding_header_supplies_no_credential() {
        let seen = Arc::new(std::sync::Mutex::new(0usize));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |id: &str| {
            if id == "site" {
                *seen_for_hint.lock().expect("lock") += 1;
            }
            id == "site"
        });
        let (port, stop, server) =
            start_server_with_trust(SECRET, clientip::loopback(), hint, Arc::new(|_: &str| {}));

        let spoofed_unknown = send(
            port,
            "GET /hook/nope?k=wrong HTTP/1.1\r\nhost: x\r\nx-forwarded-for: 127.0.0.1\r\n\r\n",
        );
        assert!(spoofed_unknown.starts_with("HTTP/1.1 401"), "{}", spoofed_unknown);

        stop.stop();
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 0);
    }

    #[test]
    fn logs_incomplete_and_oversized_requests() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|_| true);
        let (log, lines) = logger();
        let (port, stop, server) = start_server_with_log(SECRET, hint, log);

        let incomplete =
            send_request(port, &format!("GET /hook/site?k={} HTTP/1.1\r\n", SECRET), true);
        assert!(incomplete.starts_with("HTTP/1.1 400"), "{}", incomplete);

        let oversized = send(
            port,
            &format!("GET /hook/site?k={} HTTP/1.1\r\nx: {}\r\n", SECRET, "a".repeat(MAX_HEAD)),
        );
        assert!(oversized.starts_with("HTTP/1.1 431"), "{}", oversized);

        stop.stop();
        server.join().expect("join").expect("serve");
        let lines = lines.lock().expect("lock");
        assert_eq!(lines.len(), 2, "{:?}", lines);
        assert!(lines[0].contains("GET /hook/site -> 400 Bad Request"), "{}", lines[0]);
        assert!(
            lines[1].contains("GET /hook/site -> 431 Request Header Fields Too Large"),
            "{}",
            lines[1]
        );
        for line in lines.iter() {
            assert!(!line.contains(SECRET), "{}", line);
            assert!(!line.contains('?'), "{}", line);
        }
    }

    // Every status the endpoint can answer is reachable, and its reason phrase
    // matches the one the log line prints. A variant kept after the branch that
    // produced it went (415 lived in the docs for a release after its branch
    // was deleted) fails here, because nothing can produce it any more.
    #[test]
    fn every_status_is_reachable_and_named() {
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|id| id == "site");
        let (log, lines) = logger();
        let (port, stop, server) = start_server_with_log(SECRET, hint, log);

        let mut seen = std::collections::BTreeSet::new();
        let mut record = |response: &str| {
            let code = response
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u16>().ok())
                .expect("a status code");
            let first_line = response.lines().next().unwrap_or("");
            let reason = first_line
                .split_once(' ')
                .and_then(|(_, rest)| rest.split_once(' '))
                .map(|(_, reason)| reason.trim().to_string())
                .unwrap_or_default();
            let expected =
                Status::ALL.iter().find(|s| s.code() == code).expect("documented status");
            assert_eq!(reason, expected.reason(), "{}", response);
            seen.insert(code);
        };

        record(&send(port, &format!("GET /hook/site?k={} HTTP/1.1\r\nhost: x\r\n\r\n", SECRET)));
        record(&send(port, "DELETE /hook/site HTTP/1.1\r\nhost: x\r\n\r\n"));
        record(&send(port, "GET /hook/site HTTP/1.1\r\nhost: x\r\n\r\n"));
        record(&send(port, &format!("GET /hook/nope?k={} HTTP/1.1\r\nhost: x\r\n\r\n", SECRET)));
        record(&send_request(port, "GET /hook/site HTTP/1.1\r\n", true));
        record(&send(
            port,
            &format!("GET /hook/site?k={} HTTP/1.1\r\nx: {}\r\n\r\n", SECRET, "a".repeat(MAX_HEAD)),
        ));
        // 413 only comes from a GitHub-authenticated body whose declared length
        // is over the cap, so it needs a signature on the header alone.
        let sig = "sha256=".to_string() + &"a".repeat(64);
        record(&send(
            port,
            &format!(
                "POST /hook/site HTTP/1.1\r\nhost: x\r\nx-hub-signature-256: {}\r\ncontent-length: {}\r\n\r\n",
                sig,
                MAX_BODY + 1
            ),
        ));

        stop.stop();
        server.join().expect("join").expect("serve");
        let all: std::collections::BTreeSet<u16> = Status::ALL.iter().map(|s| s.code()).collect();
        assert_eq!(seen, all, "every documented status must be reachable");
        let lines = lines.lock().expect("lock");
        for status in Status::ALL {
            assert!(
                lines.iter().any(|l| l.contains(&format!("{} {}", status.code(), status.reason()))),
                "no log line for {} {}: {:?}",
                status.code(),
                status.reason(),
                lines
            );
        }
    }

    #[test]
    fn refuses_when_the_port_is_taken() {
        let taken = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = taken.local_addr().expect("addr").to_string();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|_| true);
        let result = serve(
            &addr,
            Stop::with_wake().expect("wake pipe"),
            SECRET.to_string(),
            clientip::loopback(),
            hint,
        );
        assert!(result.is_err(), "binding twice must fail");
    }
}
