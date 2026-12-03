use std::fmt::Write as _;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

static REQUEST_NUMBER: AtomicUsize = AtomicUsize::new(0);

fn argument_value(arguments: &[String], name: &str) -> Option<String> {
    let index = arguments.iter().position(|argument| argument == name)?;
    arguments.get(index + 1).cloned()
}

/// Where a test fixture reads a side file: the variable when set, else `file` in the folder that holds
/// `models/` and `registry.txt`. The folder fallback lets an in-process hub, which cannot set the
/// fake server's environment, still log spawns and bodies.
fn side_file(variable: &str, file: &str, model: Option<&str>) -> Option<PathBuf> {
    if let Ok(path) = std::env::var(variable) {
        return Some(PathBuf::from(path));
    }
    let root = std::path::Path::new(model?).parent()?.parent()?;
    root.join("registry.txt").exists().then(|| root.join(file))
}

fn read_request(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 4096];
    let mut content_length = None;
    let mut end_of_headers = None;
    loop {
        let count = stream.read(&mut buffer).ok()?;
        if count == 0 {
            break;
        }
        bytes.extend_from_slice(&buffer[..count]);
        if end_of_headers.is_none() {
            end_of_headers = bytes
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
                .map(|position| position + 4);
            if let Some(end) = end_of_headers {
                let headers = String::from_utf8_lossy(&bytes[..end]);
                content_length = headers.lines().find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().ok())
                        .flatten()
                });
            }
        }
        if let Some(end) = end_of_headers
            && bytes.len() >= end + content_length.unwrap_or_default()
        {
            break;
        }
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.split("\r\n");
    let request_line = lines.next()?;
    let mut request_parts = request_line.split_whitespace();
    let method = request_parts.next()?.to_owned();
    let path = request_parts.next()?.to_owned();
    let header_end = text.find("\r\n\r\n").unwrap_or(text.len());
    let body = text.get(header_end + 4..).unwrap_or_default().to_owned();
    Some((method, path, body))
}

fn write_response(stream: &mut TcpStream, status: &str, content_type: Option<&str>, body: &[u8]) {
    let mut response = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n", body.len());
    if let Some(content_type) = content_type {
        let _ = write!(response, "Content-Type: {content_type}\r\n");
    }
    response.push_str("Connection: close\r\n\r\n");
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.write_all(body);
}

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let port: u16 = argument_value(&arguments, "--port")
        .or_else(|| arguments.first().cloned())
        .and_then(|value| value.parse().ok())
        .unwrap_or_else(|| {
            eprintln!("test-local-server: port is required");
            std::process::exit(2)
        });
    let model = argument_value(&arguments, "-m");

    if let Some(model) = model.as_deref() {
        println!("fake server start");
        if model.contains("broken") {
            eprintln!("cannot load the model");
            std::process::exit(3);
        }
        if let Some(message) = gate_failure() {
            eprintln!("{message}");
            std::process::exit(4);
        }
        if let Some(spawn_log) = side_file("SPAWN_LOG", "spawns.txt", Some(model)) {
            let model_name = std::path::Path::new(model)
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(model);
            let line = format!("{} {model_name} {port}\n", std::process::id());
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(spawn_log)
                .and_then(|mut file| file.write_all(line.as_bytes()));
        }
        eprintln!("fake llama stderr");
    }

    let listener = TcpListener::bind(("127.0.0.1", port)).unwrap_or_else(|err| {
        eprintln!("test-local-server: cannot bind 127.0.0.1:{port}: {err}");
        std::process::exit(2)
    });
    for stream in listener.incoming().flatten() {
        let model = model.clone();
        thread::spawn(move || handle(stream, model.as_deref()));
    }
}

fn handle(mut stream: TcpStream, model: Option<&str>) {
    let Some((method, path, body_text)) = read_request(&mut stream) else {
        return;
    };

    if method == "GET" {
        if path == "/health" || path == "/healthz" {
            let ready = !env_flag("TEST_LOCAL_GATE_NEVER_READY")
                && !model.is_some_and(|model| model.contains("unready"));
            write_response(
                &mut stream,
                if ready {
                    "200 OK"
                } else {
                    "503 Service Unavailable"
                },
                None,
                b"ok",
            );
        } else {
            write_response(&mut stream, "404 Not Found", None, b"");
        }
        return;
    }

    if method != "POST" {
        write_response(&mut stream, "405 Method Not Allowed", None, b"");
        return;
    }

    if path == "/v1/chat/completions" {
        let request_number = REQUEST_NUMBER.fetch_add(1, Ordering::Relaxed) + 1;
        if env_flag("TEST_LOCAL_GATE_REJECT") {
            write_response(&mut stream, "400 Bad Request", None, b"bad template");
            return;
        }
        if let Some(body_log) = side_file("BODY_LOG", "bodies.txt", model) {
            let _ = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(body_log)
                .and_then(|mut file| file.write_all(format!("{body_text}\n").as_bytes()));
        }
        let slow_at = std::env::var("TEST_LOCAL_GATE_SLOW_AT")
            .ok()
            .and_then(|value| value.parse::<usize>().ok());
        if env_flag("TEST_LOCAL_GATE_SLOW")
            || slow_at == Some(request_number)
            || model.is_some_and(|path| {
                PathBuf::from(path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with("slow-"))
            })
        {
            hold_slow_request(model);
        }
        if body_text.contains("\"stream\":true") {
            let stream_body: &[u8] = if env_flag("TEST_LOCAL_GATE_EMPTY") {
                b"data: {\"choices\":[{\"delta\":{\"content\":\"\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            } else if env_flag("TEST_LOCAL_GATE_REASONING_ONLY") {
                b"data: {\"choices\":[{\"delta\":{\"reasoning_content\":\"thinking\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            } else {
                b"data: {\"choices\":[{\"delta\":{\"content\":\"local\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\" reply\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
            };
            write_response(
                &mut stream,
                "200 OK",
                Some("text/event-stream"),
                stream_body,
            );
        } else if model.is_some() {
            let body = br#"{"choices":[{"message":{"content":"local reply"}}]}"#;
            write_response(&mut stream, "200 OK", Some("application/json"), body);
        } else {
            let body = br#"{"id":"x","object":"chat.completion","choices":[{"index":0,"message":{"role":"assistant","content":"hello"},"finish_reason":"stop"}]}"#;
            write_response(&mut stream, "200 OK", Some("application/json"), body);
        }
    } else {
        write_response(&mut stream, "404 Not Found", None, b"");
    }
}

fn env_flag(name: &str) -> bool {
    std::env::var(name)
        .ok()
        .as_deref()
        .is_some_and(|value| value == "1")
}

fn gate_failure() -> Option<String> {
    std::env::var("TEST_LOCAL_GATE_STDERR")
        .ok()
        .filter(|value| !value.is_empty())
}

/// Holds a request for a `slow` model: until the file named by `SLOW_RELEASE_FILE` exists (at most
/// 30 s), or for 3 s when it is unset.
fn hold_slow_request(model: Option<&str>) {
    let Some(release) = side_file("SLOW_RELEASE_FILE", "release-slow", model) else {
        thread::sleep(Duration::from_secs(3));
        return;
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while !release.exists() && std::time::Instant::now() < deadline {
        thread::sleep(Duration::from_millis(5));
    }
}
