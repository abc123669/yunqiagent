//! 测试专用脚本化 HTTP 服务：验证真实 TCP 传输、断连恢复与模型重试。

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[derive(Clone)]
pub(crate) enum Reply {
    Drop,
    Redirect(String),
    DelayedDrop(std::time::Duration),
    Delayed {
        delay: std::time::Duration,
        reply: Box<Reply>,
    },
    Http {
        status: u16,
        content_type: &'static str,
        body: String,
    },
}

pub(crate) struct ScriptedServer {
    base_url: String,
    hits: Arc<AtomicUsize>,
    requests: Arc<std::sync::Mutex<Vec<String>>>,
}

impl ScriptedServer {
    pub(crate) fn start(replies: Vec<Reply>) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind scripted HTTP server");
        let port = listener.local_addr().expect("local addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let observer = Arc::clone(&hits);
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorder = Arc::clone(&requests);
        std::thread::spawn(move || {
            for reply in replies {
                let Ok((mut stream, _)) = listener.accept() else {
                    return;
                };
                observer.fetch_add(1, Ordering::SeqCst);
                recorder.lock().unwrap().push(read_request(&mut stream));
                respond(&mut stream, reply);
            }
        });
        Self {
            base_url: format!("http://127.0.0.1:{port}"),
            hits,
            requests,
        }
    }

    pub(crate) fn base_url(&self) -> &str {
        &self.base_url
    }

    pub(crate) fn requests(&self) -> Vec<String> {
        self.requests.lock().unwrap().clone()
    }

    pub(crate) fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

fn respond(stream: &mut TcpStream, reply: Reply) {
    match reply {
        Reply::Drop => {}
        Reply::Redirect(location) => {
            let _ = write!(
                stream,
                "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = stream.flush();
        }
        Reply::DelayedDrop(delay) => std::thread::sleep(delay),
        Reply::Delayed { delay, reply } => {
            std::thread::sleep(delay);
            respond(stream, *reply);
        }
        Reply::Http {
            status,
            content_type,
            body,
        } => write_response(stream, status, content_type, &body),
    }
}

fn read_request(stream: &mut TcpStream) -> String {
    let _ = stream.set_read_timeout(Some(std::time::Duration::from_secs(2)));
    let mut buf = [0u8; 4096];
    let mut seen = Vec::new();
    let end = loop {
        if let Some(pos) = seen.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return String::new(),
            Ok(n) => seen.extend_from_slice(&buf[..n]),
        }
    };
    let headers = String::from_utf8_lossy(&seen[..end]);
    let length = headers
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse::<usize>().ok())
                .flatten()
        })
        .unwrap_or_default();
    let first = end + 4;
    let remaining = length.saturating_sub(seen.len() - first);
    let _ = (&mut *stream).take(remaining as u64).read_to_end(&mut seen);
    String::from_utf8_lossy(&seen[first..]).into_owned()
}

fn write_response(stream: &mut TcpStream, status: u16, content_type: &str, body: &str) {
    let reason = match status {
        200 => "OK",
        503 => "Service Unavailable",
        _ => "Response",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}
