// Webhook hints over a plain TCP listener.
//
// The body is ignored on purpose. A hint only means "check now", and the git
// commit comparison stays the only thing that decides whether commands run, so a
// forged request can do no more than make the daemon look at a remote once.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

const MAX_HEAD: usize = 16 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);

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
    on_hint: Arc<dyn Fn(&str) -> bool + Send + Sync>,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    listener.set_nonblocking(true)?;
    eprintln!("hooksd: webhook hints on http://{} version={}", addr, crate::VERSION);
    loop {
        if stop.load(Ordering::SeqCst) {
            return Ok(());
        }
        match listener.accept() {
            Ok((stream, _peer)) => {
                let on_hint = on_hint.clone();
                thread::spawn(move || {
                    let _ = handle(stream, on_hint.as_ref());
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

fn handle(mut stream: TcpStream, on_hint: &dyn Fn(&str) -> bool) -> std::io::Result<()> {
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    let mut head = Vec::new();
    let mut buffer = [0u8; 1024];
    loop {
        let read = stream.read(&mut buffer)?;
        if read == 0 {
            return Ok(());
        }
        head.extend_from_slice(&buffer[..read]);
        if head.windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
        if head.len() > MAX_HEAD {
            return respond(stream, 431, "headers too large");
        }
    }

    let text = String::from_utf8_lossy(&head);
    let request_line = text.lines().next().unwrap_or("").to_string();
    let id = match job_from_path(&request_line) {
        Some(id) => id,
        None => return respond(stream, 404, "no job in the path"),
    };
    if on_hint(&id) {
        respond(stream, 202, "checking\n")
    } else {
        respond(stream, 404, "unknown job\n")
    }
}

fn respond(mut stream: TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        202 => "Accepted",
        404 => "Not Found",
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
    fn delivers_a_hint_to_the_matching_job() {
        let stop = Arc::new(AtomicBool::new(false));
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen_for_hint = seen.clone();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(move |id: &str| {
            seen_for_hint.lock().expect("lock").push(id.to_string());
            id == "site"
        });
        let port = {
            // Ask the OS for a free port, then hand it to serve().
            let probe = TcpListener::bind("127.0.0.1:0").expect("bind");
            probe.local_addr().expect("addr").port()
        };
        let addr = format!("127.0.0.1:{}", port);
        let stop_for_server = stop.clone();
        let server = thread::spawn(move || serve(&addr, stop_for_server, hint));

        let mut response = String::new();
        for _ in 0..100 {
            if let Ok(mut stream) = TcpStream::connect(("127.0.0.1", port)) {
                stream
                    .write_all(b"POST /hook/site HTTP/1.1\r\nhost: x\r\ncontent-length: 0\r\n\r\n")
                    .expect("write");
                let _ = stream.read_to_string(&mut response);
                break;
            }
            thread::sleep(Duration::from_millis(20));
        }
        assert!(response.starts_with("HTTP/1.1 202"), "{}", response);

        let mut not_found = String::new();
        let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect");
        stream
            .write_all(b"POST /hook/nope HTTP/1.1\r\nhost: x\r\n\r\n")
            .expect("write");
        let _ = stream.read_to_string(&mut not_found);
        assert!(not_found.starts_with("HTTP/1.1 404"), "{}", not_found);

        stop.store(true, Ordering::SeqCst);
        server.join().expect("join").expect("serve");
        assert_eq!(seen.lock().expect("lock").as_slice(), &["site".to_string(), "nope".to_string()]);
    }

    #[test]
    fn refuses_when_the_port_is_taken() {
        let taken = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = taken.local_addr().expect("addr").to_string();
        let hint: Arc<dyn Fn(&str) -> bool + Send + Sync> = Arc::new(|_| true);
        let result = serve(&addr, Arc::new(AtomicBool::new(false)), hint);
        assert!(result.is_err(), "binding twice must fail");
    }
}
