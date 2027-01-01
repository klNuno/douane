//! A stopping douane finishes what runs, within a bounded grace period.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::State,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use douane::{settings::Config, state::AppState};
use serde_json::{Value, json};
use tokio::{net::TcpListener, sync::Notify, task::JoinHandle};

struct Server {
    url: String,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve(router: Router) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    Server { url, task }
}

fn chunk(content: &str, finish: Value) -> String {
    let chunk = json!({"id":"c1","object":"chat.completion.chunk","model":"slow-model",
        "choices":[{"index":0,"delta":{"content":content},"finish_reason":finish}]});
    format!("data: {chunk}\n\n")
}

/// An upstream that starts each answer at once and finishes it only when
/// `release` is notified.
async fn held(State(release): State<Arc<Notify>>, body: Bytes) -> Response {
    let request: Value = serde_json::from_slice(&body).unwrap();
    if request["stream"] != true {
        release.notified().await;
        return Json(
            json!({"id":"c1","object":"chat.completion","model":"slow-model",
            "choices":[{"index":0,"finish_reason":"stop",
                "message":{"role":"assistant","content":"done"}}]}),
        )
        .into_response();
    }
    let parts = futures_util::stream::unfold(0, move |step| {
        let release = release.clone();
        async move {
            let part = match step {
                0 => chunk("Bon", Value::Null),
                1 => {
                    release.notified().await;
                    chunk("jour", json!("stop"))
                }
                2 => "data: [DONE]\n\n".to_owned(),
                _ => return None,
            };
            Some((Ok::<_, std::io::Error>(Bytes::from(part)), step + 1))
        }
    });
    (
        [("content-type", "text/event-stream")],
        Body::from_stream(parts),
    )
        .into_response()
}

struct Douane {
    state: Arc<AppState>,
    address: std::net::SocketAddr,
    url: String,
    key: String,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    serving: JoinHandle<std::io::Result<()>>,
    release: Arc<Notify>,
    _upstream: Server,
    _directory: tempfile::TempDir,
}

async fn start(grace_seconds: u64) -> Douane {
    let release = Arc::new(Notify::new());
    let upstream = serve(
        Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"slow-model"}]})) }),
            )
            .route("/v1/chat/completions", post(held))
            .with_state(release.clone()),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let mut config = Config::default();
    config.server.auth_dir = directory.path().join("accounts");
    config.server.database = directory.path().join("calls.sqlite");
    config.server.shutdown_grace_seconds = grace_seconds;
    let state = AppState::new(config, None).unwrap();
    let (_, key) = state
        .clients
        .create(douane::clients::ClientPatch {
            name: Some("tests".into()),
            ..Default::default()
        })
        .unwrap();
    state
        .accounts
        .import(
            json!({"type":"openai_compatible","route":"slow","base_url":format!("{}/v1", upstream.url),
                "api_key":"slow-key","dialect":"chat"}),
            None,
        )
        .await
        .unwrap();
    state.refresh_models().await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = tokio::spawn(douane::serve(listener, state.clone(), async move {
        let _ = stopped.await;
    }));
    Douane {
        state,
        address,
        url: format!("http://{address}"),
        key,
        stop: Some(stop),
        serving,
        release,
        _upstream: upstream,
        _directory: directory,
    }
}

impl Douane {
    fn post(&self, stream: bool) -> reqwest::RequestBuilder {
        reqwest::Client::new()
            .post(format!("{}/v1/chat/completions", self.url))
            .bearer_auth(&self.key)
            .json(&json!({"model":"slow/slow-model","stream":stream,
                "messages":[{"role":"user","content":"hi"}]}))
    }

    async fn in_flight(&self, calls: u64) {
        let started = Instant::now();
        while self
            .state
            .ledger
            .in_flight
            .load(std::sync::atomic::Ordering::Relaxed)
            < calls
        {
            assert!(
                started.elapsed() < Duration::from_secs(5),
                "calls never started"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    async fn refuses_connections(&self) -> bool {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(3) {
            if tokio::net::TcpStream::connect(self.address).await.is_err() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    }
}

/// A deploy stops douane with SIGTERM. The stream in flight still gets its
/// whole answer while new connections go to the next instance.
#[tokio::test]
async fn a_stopping_douane_finishes_the_stream_in_flight() {
    let mut douane = start(10).await;
    let mut stream = douane.post(true).send().await.unwrap();
    assert_eq!(stream.status(), 200);
    let first = stream.chunk().await.unwrap().unwrap();
    assert!(String::from_utf8_lossy(&first).contains("Bon"));

    douane.stop.take().unwrap().send(()).unwrap();
    assert!(douane.refuses_connections().await, "still accepting");
    douane.release.notify_one();
    let mut rest = String::new();
    while let Some(part) = stream.chunk().await.unwrap() {
        rest.push_str(&String::from_utf8_lossy(&part));
    }
    assert!(rest.contains("jour"), "{rest}");
    assert!(rest.trim_end().ends_with("data: [DONE]"), "{rest}");
    assert!(!rest.contains("error"), "{rest}");
    tokio::time::timeout(Duration::from_secs(3), &mut douane.serving)
        .await
        .expect("douane stops once the stream ends")
        .unwrap()
        .unwrap();
    douane.state.ledger.flush().await;
    let calls = douane.state.ledger.calls(5).await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].error, None);
}

/// Claude Code ends the turn on an unknown error inside an answer and asks
/// again on an overload, which the next douane then serves.
#[tokio::test]
async fn a_stopping_douane_has_claude_code_ask_again() {
    let mut douane = start(1).await;
    let mut stream = reqwest::Client::new()
        .post(format!("{}/v1/messages", douane.url))
        .bearer_auth(&douane.key)
        .json(
            &json!({"model":"slow/slow-model","stream":true,"max_tokens":16,
            "messages":[{"role":"user","content":"hi"}]}),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    stream.chunk().await.unwrap().unwrap();
    douane.stop.take().unwrap().send(()).unwrap();
    let mut rest = String::new();
    while let Some(part) = tokio::time::timeout(Duration::from_secs(5), stream.chunk())
        .await
        .expect("the stream ends after the grace period")
        .unwrap()
    {
        rest.push_str(&String::from_utf8_lossy(&part));
    }
    assert!(rest.contains("overloaded_error"), "{rest}");
    assert!(rest.contains("douane stopped"), "{rest}");
}

/// A request that outlasts the grace period ends before the supervisor's
/// SIGKILL: the client reads why, the call is recorded, and douane returns
/// so it can save its quotas and ledger.
#[tokio::test]
async fn a_stopping_douane_ends_what_outlasts_its_grace_period() {
    let mut douane = start(1).await;
    let mut stream = douane.post(true).send().await.unwrap();
    assert_eq!(stream.status(), 200);
    stream.chunk().await.unwrap().unwrap();
    let buffered = tokio::spawn(douane.post(false).send());
    douane.in_flight(2).await;

    let stopping = Instant::now();
    douane.stop.take().unwrap().send(()).unwrap();
    let mut rest = String::new();
    while let Some(part) = tokio::time::timeout(Duration::from_secs(5), stream.chunk())
        .await
        .expect("the stream ends after the grace period")
        .unwrap()
    {
        rest.push_str(&String::from_utf8_lossy(&part));
    }
    let frame = rest
        .split("\n\n")
        .find(|frame| frame.starts_with("event: error"))
        .unwrap_or_else(|| panic!("no error frame: {rest}"));
    assert!(frame.contains("douane stopped"), "{frame}");
    assert_eq!(rest.matches("event: error").count(), 1, "{rest}");
    let buffered = buffered.await.unwrap().unwrap();
    assert_eq!(buffered.status(), 503);
    let body: Value = buffered.json().await.unwrap();
    assert!(
        body["error"]["message"]
            .as_str()
            .unwrap()
            .contains("douane stopped"),
        "{body}"
    );
    tokio::time::timeout(Duration::from_secs(4), &mut douane.serving)
        .await
        .expect("douane returns after the grace period")
        .unwrap()
        .unwrap();
    let stopped = stopping.elapsed();
    assert!(
        (Duration::from_millis(900)..Duration::from_secs(4)).contains(&stopped),
        "{stopped:?}"
    );
    assert_eq!(
        douane
            .state
            .ledger
            .in_flight
            .load(std::sync::atomic::Ordering::Relaxed),
        0
    );
    douane.state.ledger.flush().await;
    let calls = douane.state.ledger.calls(5).await;
    assert_eq!(calls.len(), 2);
    for call in &calls {
        let error = call.error.as_deref().unwrap_or_default();
        assert!(error.contains("douane stopped"), "{error}");
    }
}

/// Kills the binary if a test fails before it exits.
#[cfg(unix)]
struct Child(std::process::Child);

#[cfg(unix)]
impl Drop for Child {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// The audit's restart, through the binary: SIGTERM while a stream runs.
/// The stream ends with a readable event before any supervisor SIGKILL,
/// the process exits cleanly and the ledger on disk holds the call.
#[cfg(unix)]
#[tokio::test]
async fn sigterm_ends_the_binary_within_its_grace_period() {
    let release = Arc::new(Notify::new());
    let upstream = serve(
        Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"slow-model"}]})) }),
            )
            .route("/v1/chat/completions", post(held))
            .with_state(release.clone()),
    )
    .await;
    let directory = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let config = directory.path().join("douane.toml");
    std::fs::write(
        &config,
        format!(
            "[server]\nlisten = '127.0.0.1:{port}'\nauth_dir = 'auth'\ndatabase = 'calls.sqlite'\nshutdown_grace_seconds = 2\n"
        ),
    )
    .unwrap();
    let log = std::fs::File::create(directory.path().join("douane.log")).unwrap();
    let mut child = Child(
        std::process::Command::new(env!("CARGO_BIN_EXE_douane"))
            .args(["--config", config.to_str().unwrap()])
            .current_dir(directory.path())
            .env("RUST_LOG", "douane=info")
            .stdout(log)
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let url = format!("http://127.0.0.1:{port}");
    let client = reqwest::Client::new();
    let started = Instant::now();
    while client.get(format!("{url}/health")).send().await.is_err() {
        assert!(started.elapsed() < Duration::from_secs(30), "never ready");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let admin = |path: &str, body: Value| {
        client
            .post(format!("{url}/admin/api{path}"))
            .json(&body)
            .send()
    };
    let imported = admin(
        "/accounts/import",
        json!({"type":"openai_compatible","route":"slow","base_url":format!("{}/v1", upstream.url),
            "api_key":"slow-key","dialect":"chat"}),
    )
    .await
    .unwrap();
    assert!(imported.status().is_success(), "{}", imported.status());
    admin("/models/refresh", json!({})).await.unwrap();
    let created: Value = admin("/clients", json!({"name":"tests"}))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let key = created["key"].as_str().unwrap();

    let mut stream = client
        .post(format!("{url}/v1/chat/completions"))
        .bearer_auth(key)
        .json(&json!({"model":"slow/slow-model","stream":true,
            "messages":[{"role":"user","content":"hi"}]}))
        .send()
        .await
        .unwrap();
    assert_eq!(stream.status(), 200);
    stream.chunk().await.unwrap().unwrap();

    let terminated = Instant::now();
    let pid = child.0.id().to_string();
    let kill = std::process::Command::new("kill")
        .args(["-TERM", &pid])
        .status()
        .unwrap();
    assert!(kill.success());
    let mut rest = String::new();
    while let Some(part) = tokio::time::timeout(Duration::from_secs(10), stream.chunk())
        .await
        .expect("the stream ends after the grace period")
        .unwrap()
    {
        rest.push_str(&String::from_utf8_lossy(&part));
    }
    assert!(rest.contains("event: error"), "{rest}");
    assert!(rest.contains("douane stopped"), "{rest}");
    let status = loop {
        if let Some(status) = child.0.try_wait().unwrap() {
            break status;
        }
        assert!(
            terminated.elapsed() < Duration::from_secs(10),
            "douane exits before a 30 s SIGKILL"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let stopped = terminated.elapsed();
    assert!(status.success(), "{status}");
    assert!(
        (Duration::from_millis(1900)..Duration::from_secs(10)).contains(&stopped),
        "{stopped:?}"
    );
    let calls = rusqlite::Connection::open(directory.path().join("calls.sqlite")).unwrap();
    let error: String = calls
        .query_row(
            "SELECT error FROM subscription_calls WHERE model LIKE '%slow-model'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(error.contains("douane stopped"), "{error}");
    let log = std::fs::read_to_string(directory.path().join("douane.log")).unwrap();
    assert!(log.contains("grace period over"), "{log}");
    assert!(!log.contains("slow-key"), "{log}");
}

async fn socket_request(
    douane: &Douane,
    model: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    use futures_util::SinkExt;
    use tokio_tungstenite::tungstenite::{Message, client::IntoClientRequest};
    let mut upgrade = format!("ws://{}/v1/responses", douane.address)
        .into_client_request()
        .unwrap();
    upgrade.headers_mut().insert(
        "authorization",
        format!("Bearer {}", douane.key).parse().unwrap(),
    );
    let (mut socket, _) = tokio_tungstenite::connect_async(upgrade).await.unwrap();
    let request = json!({"type":"response.create","model":model,"input":"hi","stream":true});
    socket
        .send(Message::Text(request.to_string().into()))
        .await
        .unwrap();
    socket
}

#[tokio::test]
async fn shutdown_waits_for_a_native_socket_connecting_to_the_provider() {
    let mut douane = start(5).await;
    let connecting = Arc::new(Notify::new());
    let arrived = connecting.clone();
    let release = douane.release.clone();
    let upstream = serve(
        Router::new()
            .route(
                "/v1/models",
                get(|| async { Json(json!({"data":[{"id":"slow-model"}]})) }),
            )
            .fallback(move |headers: axum::http::HeaderMap| async move {
                if !headers.contains_key("upgrade") {
                    return Json(json!({"data":[{"id":"slow-model"}]})).into_response();
                }
                arrived.notify_one();
                release.notified().await;
                axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response()
            }),
    )
    .await;
    douane.state.accounts.import(json!({"type":"openai_compatible","base_url":upstream.url,"access_token":"fixture-local","models":["slow-model"]}),None).await.unwrap();
    douane.state.refresh_models().await;
    let _socket = socket_request(&douane, "openai_compatible/slow-model").await;
    tokio::time::timeout(Duration::from_secs(3), connecting.notified())
        .await
        .unwrap();
    douane.stop.take().unwrap().send(()).unwrap();
    assert!(douane.refuses_connections().await);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut douane.serving)
            .await
            .is_err()
    );
    douane.release.notify_one();
    tokio::time::timeout(Duration::from_secs(2), douane.serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

/// Upgraded sockets no longer count as HTTP connections. Their active calls
/// must get the same grace even when the HTTP listener closes immediately.
#[tokio::test]
async fn shutdown_waits_for_calls_after_the_last_http_connection_closes() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let mut douane = start(5).await;
    let mut socket = socket_request(&douane, "slow/slow-model").await;
    douane.in_flight(1).await;
    douane.stop.take().unwrap().send(()).unwrap();
    assert!(douane.refuses_connections().await);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut douane.serving)
            .await
            .is_err()
    );
    // A second turn on this socket is refused without closing the first.
    let next = json!({"type":"response.create","stream_id":"next","model":"slow/slow-model","input":"more"});
    socket
        .send(Message::Text(next.to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(message) = socket.next().await {
            if let Message::Text(text) = message.unwrap() {
                let event: Value = serde_json::from_str(&text).unwrap();
                if event["type"] == "error" {
                    assert_eq!(event["stream_id"], "next");
                    assert_eq!(event["status"], 503);
                    return;
                }
            }
        }
        panic!("no refusal for the second turn");
    })
    .await
    .unwrap();
    douane.release.notify_one();
    tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(message) = socket.next().await {
            if let Message::Text(text) = message.unwrap() {
                let event: Value = serde_json::from_str(&text).unwrap();
                assert_ne!(event["type"], "error", "{event}");
                if event["type"] == "response.completed" {
                    return;
                }
            }
        }
        panic!("socket closed before response.completed");
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(2), douane.serving)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}
