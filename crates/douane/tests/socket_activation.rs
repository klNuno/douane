#![cfg(target_os = "linux")]

use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    os::fd::OwnedFd,
    process::{Child, Command, Stdio},
    time::Duration,
};

struct Server(Child);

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
            r#"export LISTEN_PID=$$ LISTEN_FDS=1; exec "$@" 3<&0 </dev/null"#,
            "activate",
            env!("CARGO_BIN_EXE_douane"),
            "--listen",
            &addr.to_string(),
        ])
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
fn a_request_queued_between_service_processes_reaches_the_next_one() {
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
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    for _ in 0..2 {
        let mut queued = TcpStream::connect(addr).unwrap();
        queued
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        queued
            .write_all(b"GET /health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .unwrap();
        // The supervisor owns the socket across both service lifetimes.
        let mut server = Server(
            service(&listener, addr)
                .current_dir(dir.path())
                .spawn()
                .unwrap(),
        );
        let mut response = String::new();
        queued.read_to_string(&mut response).unwrap_or_else(|e| {
            panic!(
                "queued request failed: {e}, exit: {:?}",
                server.0.try_wait()
            )
        });
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
    }
}
