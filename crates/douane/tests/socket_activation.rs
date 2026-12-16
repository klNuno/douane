#![cfg(target_os = "linux")]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::fd::OwnedFd,
    os::unix::net::UnixStream,
    process::{Child, Command, Stdio},
    time::Duration,
};

const TIMEOUT: Duration = Duration::from_secs(30);

struct Server(Child, BufReader<UnixStream>);

impl Server {
    fn start(mut command: Command) -> Self {
        let (reader, writer) = UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(TIMEOUT)).unwrap();
        let child = command
            .env("RUST_LOG", "douane=info")
            .stdout(Stdio::from(OwnedFd::from(writer)))
            .spawn()
            .unwrap();
        Self(child, BufReader::new(reader))
    }

    fn terminate(&mut self) {
        let status = Command::new("kill")
            .arg("-TERM")
            .arg(self.0.id().to_string())
            .status()
            .unwrap();
        assert!(status.success());
        // Wait for the shutdown notification before queuing the next request.
        assert!(
            self.1
                .by_ref()
                .lines()
                .any(|line| line.unwrap().contains("stopping:"))
        );
    }

    fn expect_clean_exit(mut self) {
        // Bound the wait for the child's log descriptor to close.
        std::io::copy(&mut self.1, &mut std::io::sink()).unwrap();
        assert!(self.0.wait().unwrap().success());
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn service(listener: &TcpListener, addr: SocketAddr) -> Command {
    let mut command = Command::new("sh");
    command
        .args([
            "-c",
            r#"export LISTEN_PID=${LISTEN_PID:-$$}; exec "$@" 3<&0 </dev/null"#,
            "activate",
            env!("CARGO_BIN_EXE_douane"),
            "--listen",
            &addr.to_string(),
        ])
        .env_remove("LISTEN_PID")
        .env("LISTEN_FDS", "1")
        .env_remove("LISTEN_FDS_FIRST_FD")
        .stdin(Stdio::from(OwnedFd::from(listener.try_clone().unwrap())));
    command
}

#[test]
fn mismatched_activation_socket_fails_before_initializing_state() {
    let dir = tempfile::tempdir().unwrap();
    let supplied = TcpListener::bind("127.0.0.1:0").unwrap();
    let expected = TcpListener::bind("127.0.0.1:0").unwrap();
    let output = service(&supplied, expected.local_addr().unwrap())
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("systemd socket is not listening"));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

#[test]
fn multiple_sockets_are_rejected_before_initializing_state() {
    let dir = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let other = TcpListener::bind("127.0.0.1:0").unwrap();
    let output = service(&listener, other.local_addr().unwrap())
        .env("LISTEN_FDS", "2")
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("expected one systemd"));
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
}

fn fixture() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("douane.toml"),
        "[server]\nauth_dir = 'auth'\ndatabase = 'requests.sqlite'\n",
    )
    .unwrap();
    std::fs::write(
        dir.path().join("models.dev.json"),
        r#"{"example":{"models":{}}}"#,
    )
    .unwrap();
    dir
}

#[test]
fn a_foreign_pid_uses_the_standalone_bind() {
    let dir = fixture();
    let supplied = TcpListener::bind("127.0.0.1:0").unwrap();
    let busy = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = busy.local_addr().unwrap();
    let output = service(&supplied, addr)
        .env("LISTEN_PID", std::process::id().to_string())
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains(&format!("binding {addr}")));
}

#[test]
fn a_request_queued_during_graceful_shutdown_reaches_the_next_process() {
    let dir = fixture();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let start = || {
        let mut command = service(&listener, addr);
        command.current_dir(dir.path());
        Server::start(command)
    };
    let mut first = start();
    // Wait until the first server is reading the body, then hold it open.
    let mut active = TcpStream::connect(addr).unwrap();
    active.set_read_timeout(Some(TIMEOUT)).unwrap();
    active.write_all(b"POST /v1/messages HTTP/1.1\r\nHost: localhost\r\nExpect: 100-continue\r\nContent-Length: 2\r\nConnection: close\r\n\r\n").unwrap();
    let mut interim = [0; 25];
    active.read_exact(&mut interim).unwrap();
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    first.terminate();
    let mut queued = TcpStream::connect(addr).unwrap();
    queued.set_read_timeout(Some(TIMEOUT)).unwrap();
    queued
        .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .unwrap();
    assert!(first.0.try_wait().unwrap().is_none());
    active.write_all(b"{}").unwrap();
    let mut response = String::new();
    active.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 401"), "{response}");
    first.expect_clean_exit();

    // A reply from the old process must not count as a successful handoff.
    queued.set_nonblocking(true).unwrap();
    assert_eq!(
        queued
            .peek(&mut [0])
            .expect_err("the first server answered or closed the queued connection")
            .kind(),
        std::io::ErrorKind::WouldBlock
    );
    queued.set_nonblocking(false).unwrap();

    let mut second = start();
    response.clear();
    queued.read_to_string(&mut response).unwrap();
    assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    second.terminate();
    second.expect_clean_exit();
}
