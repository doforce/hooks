// Webhook triggers over a plain TCP listener.
//
// The body is ignored on purpose. Even an authenticated request only means
// "check now", and the git commit comparison stays the only thing that decides
// whether commands run. Authentication keeps strangers from making the daemon
// ask git at all, and the JSON content-type requirement keeps the endpoint to
// JSON webhook senders.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const MAX_HEAD: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
const SECRET_HEADER: &str = "x-webhook-secret";

// Returns the job id from "/hook/<id>" or "/<id>". None means the path names no job.
pub fn job_from_path(request_line: &str) -> Option<String> {
    let mut parts = request_line.split_whitespace();
    let _method = parts.next()?;
    let target = parts.next()?;
    let path = target.split(['?', '#']).next().unwrap_or("");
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

pub fn serve(
    addr: &str,
    stop: Arc<AtomicBool>,
    secret: String,
    on_hint: Arc<dyn Fn(&str) -> bool + Send + Sync>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    eprintln!("hooksd: webhook listener on http://{} version={}", addr, crate::VERSION);
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _peer)) => {
                let on_hint = on_hint.clone();
                let secret = secret.clone();
                thread::spawn(move || {
                    let _ = handle(stream, secret, on_hint.as_ref());
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(50));
            }
            Err(e) => {
                eprintln!("hooksd: webhook accept failed: {}", e);
                thread::sleep(Duration::from_millis(200));
            }
        }
    }
}

fn handle(mut stream: TcpStream, secret: String, on_hint: &dyn Fn(&str) -> bool) -> std::io::Result<()> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    let header_end = loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return respond(stream, 400, "incomplete request\n");
        }
        head.extend_from_slice(&buffer[..read]);
        if let Some(pos) = head.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        if head.len() > MAX_HEAD {
            return respond(stream, 431, "headers too large\n");
        }
    };
    if header_end > MAX_HEAD {
        return respond(stream, 431, "headers too large\n");
    }

    // Only the head is parsed as text. A JSON body may arrive in the same read
    // and is intentionally ignored.
    let text = String::from_utf8_lossy(&head[..header_end]);
    if !authorized(&text, &secret) {
        return respond(stream, 401, "unauthorized\n");
    }
    if !json_content_type(&text) {
        return respond(stream, 415, "content-type must be application/json\n");
    }

    let request_line = text.lines().next().unwrap_or("");
    let id = match job_from_path(request_line) {
        Some(id) => id,
        None => return respond(stream, 404, "no job in the path\n"),
    };
    if on_hint(&id) {
        respond(stream, 202, "checking\n")
    } else {
        respond(stream, 404, "unknown job or not a webhook job\n")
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

fn json_content_type(head: &str) -> bool {
    let Some(value) = header_value(head, "content-type") else {
        return false;
    };
    let media_type = value.split(';').next().unwrap_or("").trim();
    media_type.eq_ignore_ascii_case("application/json")
}

fn presented_secret(head: &str) -> Option<&str> {
    if let Some(value) = header_value(head, SECRET_HEADER) {
        return Some(value);
    }
    let auth = header_value(head, "authorization")?;
    let (scheme, token) = auth.split_once(' ')?;
    if scheme.eq_ignore_ascii_case("bearer") {
        Some(token.trim())
    } else {
        None
    }
}

fn authorized(head: &str, expected: &str) -> bool {
    if expected.is_empty() {
        return false;
    }
    match presented_secret(head) {
        Some(presented) => constant_time_eq(presented.as_bytes(), expected.as_bytes()),
        None => false,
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

fn respond(mut stream: TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        202 => "Accepted",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        _ => "OK",
    };
    let response = format!(
        "HTTP/1.1 {} {}\r\ncontent-type: text/plain; charset=utf-8\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        status,
        reason,
        body.len(),
        body
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "s3cret-token";

    fn start_server(secret: &str, hint: Arc<dyn Fn(&str) -> bool + Send + Sync>) -> (u16, Arc<AtomicBool>, thread::JoinHandle<std::io::Result<()>>) {
        let stop = Arc::new(AtomicBool::new(false));
        let port = {
            let probe = TcpListener::bind("127.0.0.1:0").expect("bind");
            probe.local_addr().expect("addr").port()
        };
        let addr = format!("127.0.0.1:{}", port);
        let stop_for_server = stop.clone();
        let secret = secret.to_string();
        let server = thread::spawn(move || serve(&addr, stop_for_server, secret, hint));
        (port, stop, server)
    }

    fn send(port: u16, request: &str) -> String {
        let mut response = String::new();
        for _ in 0..100 {
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                stream.write_all(request.as_bytes()).expect("write");
                let _ = stream.read_to_string(&mut response);
                return response;
            }
            thread::sleep(Duration::from_millis(20));
        }
        panic!("could not connect to test server");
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
    fn only_application_json_is_accepted() {
        assert!(json_content_type("POST /hook/site HTTP/1.1\r\ncontent-type: application/json"));
        assert!(json_content_type("POST /hook/site HTTP/1.1\r\nContent-Type: Application/JSON; charset=utf-8"));
        assert!(!json_content_type("POST /hook/site HTTP/1.1\r\ncontent-type: text/plain"));
        assert!(!json_content_type("POST /hook/site HTTP/1.1\r\ncontent-type: application/jsonp"));
        assert!(!json_content_type("POST /hook/site HTTP/1.1\r\nhost: x"));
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

        stop.store(true, Ordering::SeqCst);
        server.join().expect("join").expect("serve");
        assert_eq!(seen.lock().expect("lock").as_slice(), &["site".to_string(), "nope".to_string()]);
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

        stop.store(true, Ordering::SeqCst);
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 0, "unauthorized requests must not trigger a job");
    }

    #[test]
    fn rejects_non_json_content_types() {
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
        assert!(plain.starts_with("HTTP/1.1 415"), "{}", plain);

        let missing = send(
            port,
            &format!(
                "POST /hook/site HTTP/1.1\r\nhost: x\r\nx-webhook-secret: {}\r\n\r\n",
                SECRET
            ),
        );
        assert!(missing.starts_with("HTTP/1.1 415"), "{}", missing);

        stop.store(true, Ordering::SeqCst);
        server.join().expect("join").expect("serve");
        assert_eq!(*seen.lock().expect("lock"), 0, "rejected requests must not trigger a job");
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
        stop.store(true, Ordering::SeqCst);
        server.join().expect("join").expect("serve");
    }

    #[test]
    fn refuses_when_the_port_is_taken() {
        let taken = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = taken.local_addr().expect("addr").to_string();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|_| true);
        let result = serve(&addr, Arc::new(AtomicBool::new(false)), SECRET.to_string(), hint);
        assert!(result.is_err(), "binding twice must fail");
    }
}
