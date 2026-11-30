use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn start(extra: &[(&str, &str)]) -> (Server, u16) {
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let binary = std::path::Path::new(env!("CARGO_BIN_EXE_test-local-server"));
    let mut command = Command::new(binary);
    command
        .arg("--port")
        .arg(port.to_string())
        .arg("-m")
        .arg("m.gguf")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    for (key, value) in extra {
        command.env(key, value);
    }
    let child = command.spawn().unwrap();
    (Server(child), port)
}

fn connect(port: u16) -> TcpStream {
    (0..100)
        .find_map(|_| {
            TcpStream::connect(("127.0.0.1", port)).ok().or_else(|| {
                std::thread::sleep(Duration::from_millis(10));
                None
            })
        })
        .unwrap()
}

fn request(port: u16, method: &str, path: &str, body: &str) -> String {
    let mut stream = connect(port);
    write!(
        stream,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[test]
fn fixture_modes_cover_gate_responses() {
    for extra in [
        (vec![], "200 OK"),
        (vec![("TEST_LOCAL_GATE_EMPTY", "1")], "200 OK"),
        (vec![("TEST_LOCAL_GATE_REASONING_ONLY", "1")], "200 OK"),
        (vec![("TEST_LOCAL_GATE_REJECT", "1")], "400 Bad Request"),
    ] {
        let (_server, port) = start(&extra.0);
        let response = request(port, "POST", "/v1/chat/completions", r#"{"stream":true}"#);
        assert!(response.contains(extra.1), "{}", response);
        if extra.1 == "200 OK" {
            assert!(response.contains("text/event-stream"));
            assert!(response.contains("data:"));
            assert!(response.contains("[DONE]"));
        }
    }

    let (_server, port) = start(&[("TEST_LOCAL_GATE_NEVER_READY", "1")]);
    assert!(request(port, "GET", "/health", "").contains("503 Service Unavailable"));
}

#[test]
fn fixture_stderr_mode_exits_before_readiness() {
    let (mut server, port) = start(&[("TEST_LOCAL_GATE_STDERR", "unknown architecture 'generic'")]);
    let status = server.0.wait().unwrap();
    assert!(!status.success());
    let mut stderr = String::new();
    server
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(stderr.contains("unknown architecture"));
    assert!(TcpStream::connect(("127.0.0.1", port)).is_err());
}

#[test]
fn fixture_slow_mode_holds_the_first_request() {
    let (_server, port) = start(&[("TEST_LOCAL_GATE_SLOW", "1")]);
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let response = request(port, "POST", "/v1/chat/completions", r#"{"stream":true}"#);
        done_tx.send(response).unwrap();
    });
    assert!(done_rx.recv_timeout(Duration::from_millis(100)).is_err());
}
