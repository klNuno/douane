//! `auto/<name>` models: one id served by several sources, against loopback
//! upstreams.
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
};
use douane::{
    settings::{AutoModel, Config},
    state::AppState,
};
use reqwest::Method;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::{net::TcpListener, task::JoinHandle};

const AUTO: &str = "auto/deepseek-flash";

/// What each API key was asked, and what it answers instead of 200.
#[derive(Default)]
struct Upstream {
    seen: Mutex<Vec<(String, Value)>>,
    refused: Mutex<BTreeMap<String, (StatusCode, Option<u64>)>>,
}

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

async fn answer(
    State(upstream): State<Arc<Upstream>>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    let key = headers["authorization"]
        .to_str()
        .unwrap()
        .trim_start_matches("Bearer ")
        .to_owned();
    // The effort probe of the catalog refresh has no messages.
    if body["messages"].as_array().is_some_and(Vec::is_empty) {
        return (StatusCode::BAD_REQUEST, Json(json!({"error":"empty"}))).into_response();
    }
    upstream
        .seen
        .lock()
        .unwrap()
        .push((key.clone(), body.clone()));
    if let Some((status, retry)) = upstream.refused.lock().unwrap().get(&key).copied() {
        let mut refusal = (status, Json(json!({"error":{"message":"spent"}}))).into_response();
        if let Some(seconds) = retry {
            refusal
                .headers_mut()
                .insert("retry-after", seconds.to_string().parse().unwrap());
        }
        return refusal;
    }
    if body["stream"] == true {
        let chunk = json!({"id":"c","object":"chat.completion.chunk","model":body["model"],
            "choices":[{"index":0,"delta":{"role":"assistant","content":key},"finish_reason":"stop"}]});
        return (
            [("content-type", "text/event-stream")],
            format!("data: {chunk}\n\ndata: [DONE]\n\n"),
        )
            .into_response();
    }
    Json(
        json!({"id":"c","object":"chat.completion","model":body["model"],
        "choices":[{"index":0,"message":{"role":"assistant","content":key},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":3,"completion_tokens":1}}),
    )
    .into_response()
}

/// Codex's way to end a Responses stream: the items on the way, then an empty
/// `output`.
async fn respond(State(upstream): State<Arc<Upstream>>, Json(body): Json<Value>) -> Response {
    upstream.seen.lock().unwrap().push(("kept".into(), body));
    let events = [
        json!({"type":"response.created","response":{"id":"resp_1","output":[]}}),
        json!({"type":"response.output_item.done","output_index":0,"item":{"type":"message",
            "role":"assistant","content":[{"type":"output_text","text":"first answer"}]}}),
        json!({"type":"response.completed","response":{"id":"resp_1","output":[]}}),
    ];
    let body: String = events
        .iter()
        .map(|event| {
            format!(
                "event: {}\ndata: {event}\n\n",
                event["type"].as_str().unwrap()
            )
        })
        .collect();
    ([("content-type", "text/event-stream")], body).into_response()
}

struct Gateway {
    key: String,
    state: Arc<AppState>,
    upstream: Arc<Upstream>,
    server: Server,
    client: reqwest::Client,
    _upstream_server: Server,
    _directory: TempDir,
}

impl Gateway {
    /// Three routes of one API: `one` and `two` in the auto model, `paid` not.
    async fn new() -> Self {
        let upstream = Arc::new(Upstream::default());
        let upstream_server = serve(
            Router::new()
                .route(
                    "/v1/models",
                    get(|| async {
                        Json(json!({"data":[
                            {"id":"flash","name":"DeepSeek Flash","context_length":1000,
                             "thinking":{"levels":["none","low","high"]}},
                            {"id":"flash-old","context_length":800}]}))
                    }),
                )
                .route("/v1/chat/completions", post(answer))
                .route("/v1/responses", post(respond))
                .with_state(upstream.clone()),
        )
        .await;
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("accounts");
        config.server.database = directory.path().join("calls.sqlite");
        config.auto_models.insert(
            "deepseek-flash".into(),
            AutoModel {
                name: Some("DeepSeek Flash Auto".into()),
                models: vec![
                    "one/flash".into(),
                    "missing/flash".into(),
                    "two/flash-old".into(),
                ],
            },
        );
        let state = AppState::new(config, Some(directory.path().join("douane.toml"))).unwrap();
        let (_, key) = state
            .clients
            .create(douane::clients::ClientPatch {
                name: Some("tests".into()),
                ..Default::default()
            })
            .unwrap();
        for (route, dialect) in [
            ("one", "chat"),
            ("two", "chat"),
            ("paid", "chat"),
            ("kept", "responses"),
        ] {
            state
                .accounts
                .import(
                    json!({"type":"openai_compatible","route":route,"dialect":dialect,
                        "base_url":format!("{}/v1", upstream_server.url),"api_key":route}),
                    None,
                )
                .await
                .unwrap();
        }
        state.refresh_models().await;
        let server = serve(douane::router(state.clone())).await;
        Self {
            key: key.clone(),
            state,
            upstream,
            server,
            client: reqwest::Client::builder()
                .timeout(Duration::from_secs(5))
                .default_headers(
                    [(
                        reqwest::header::AUTHORIZATION,
                        format!("Bearer {key}").parse().unwrap(),
                    )]
                    .into_iter()
                    .collect(),
                )
                .build()
                .unwrap(),
            _upstream_server: upstream_server,
            _directory: directory,
        }
    }

    async fn send(&self, session: &str, extra: Value) -> reqwest::Response {
        let mut body = json!({"model":AUTO,"messages":[{"role":"user","content":"hi"}]});
        for (key, value) in extra.as_object().unwrap() {
            body[key] = value.clone();
        }
        self.client
            .post(format!("{}/v1/chat/completions", self.server.url))
            .header("x-session-id", session)
            .json(&body)
            .send()
            .await
            .unwrap()
    }

    /// The status, the source douane names, and the keys asked on the way.
    async fn ask(&self, session: &str) -> (u16, Option<String>, Vec<String>) {
        self.upstream.seen.lock().unwrap().clear();
        let response = self.send(session, json!({})).await;
        let source = response
            .headers()
            .get("x-douane-source")
            .map(|v| v.to_str().unwrap().to_owned());
        let asked = self.upstream.seen.lock().unwrap();
        (
            response.status().as_u16(),
            source,
            asked.iter().map(|(key, _)| key.clone()).collect(),
        )
    }

    fn refuse(&self, key: &str, status: u16, retry: Option<u64>) {
        self.upstream
            .refused
            .lock()
            .unwrap()
            .insert(key.into(), (StatusCode::from_u16(status).unwrap(), retry));
    }

    async fn socket(&self) -> Socket {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut upgrade = format!("{}/v1/responses", self.server.url.replace("http", "ws"))
            .into_client_request()
            .unwrap();
        upgrade.headers_mut().insert(
            "authorization",
            format!("Bearer {}", self.key).parse().unwrap(),
        );
        tokio_tungstenite::connect_async(upgrade).await.unwrap().0
    }

    async fn switch(&self, id: &str, enabled: bool) {
        let saved = self
            .client
            .patch(format!("{}/admin/api/models", self.server.url))
            .json(&json!({"ids":[id],"enabled":enabled}))
            .send()
            .await
            .unwrap();
        assert_eq!(saved.status(), 200);
    }

    fn file(&self) -> PathBuf {
        self.state.config_path.clone().unwrap()
    }

    fn admin(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client
            .request(method, format!("{}/admin/api{path}", self.server.url))
    }

    /// Creates or replaces an auto model as the Models page does.
    async fn put(&self, name: &str, body: Value) -> (u16, Value) {
        let saved = self
            .admin(Method::PUT, &format!("/auto-models/{name}"))
            .json(&body)
            .send()
            .await
            .unwrap();
        (
            saved.status().as_u16(),
            saved.json().await.unwrap_or_default(),
        )
    }

    async fn delete(&self, name: &str) -> u16 {
        self.admin(Method::DELETE, &format!("/auto-models/{name}"))
            .send()
            .await
            .unwrap()
            .status()
            .as_u16()
    }

    async fn autos(&self) -> Value {
        let listed = self.admin(Method::GET, "/auto-models").send().await;
        listed.unwrap().json().await.unwrap()
    }

    async fn rows(&self) -> Vec<Value> {
        let listed: Value = self
            .client
            .get(format!("{}/v1/models", self.server.url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        listed["data"].as_array().unwrap().clone()
    }
}

fn from(source: &str, asked: &[&str]) -> (u16, Option<String>, Vec<String>) {
    let asked = asked.iter().map(|key| (*key).to_owned()).collect();
    (200, Some(source.into()), asked)
}

#[tokio::test]
async fn a_spent_source_gives_way_to_the_next_one_and_never_to_an_unlisted_one() {
    let gateway = Gateway::new().await;
    assert_eq!(gateway.ask("a").await, from("one/flash", &["one"]));
    gateway.refuse("one", 429, Some(3600));
    assert_eq!(
        gateway.ask("a").await,
        from("two/flash-old", &["one", "two"])
    );
    // The model each source is asked for is its own.
    let models: Vec<Value> = gateway
        .upstream
        .seen
        .lock()
        .unwrap()
        .iter()
        .map(|(_, body)| body["model"].clone())
        .collect();
    assert_eq!(models, [json!("flash"), json!("flash-old")]);
    // Every other conversation knows that `one` rests.
    assert_eq!(gateway.ask("b").await, from("two/flash-old", &["two"]));
    gateway.refuse("two", 429, Some(60));
    let (status, source, asked) = gateway.ask("b").await;
    assert_eq!((status, source), (429, None));
    assert!(!asked.contains(&"paid".to_owned()), "{asked:?}");
    // With every source resting, the client waits for the first one back.
    let refused = gateway.send("b", json!({})).await;
    let wait: u64 = refused.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(wait <= 60, "{wait}");
}

#[tokio::test]
async fn a_conversation_stays_on_the_source_that_answered_it() {
    let gateway = Gateway::new().await;
    // A source switched off on the Models page is passed over.
    gateway.switch("one/flash", false).await;
    assert_eq!(gateway.ask("a").await, from("two/flash-old", &["two"]));
    gateway.switch("one/flash", true).await;
    assert_eq!(gateway.ask("a").await, from("two/flash-old", &["two"]));
    assert_eq!(gateway.ask("new").await, from("one/flash", &["one"]));
}

#[tokio::test]
async fn a_source_that_is_down_gives_way() {
    let gateway = Gateway::new().await;
    gateway.refuse("one", 500, None);
    let (status, source, asked) = gateway.ask("a").await;
    assert_eq!((status, source.as_deref()), (200, Some("two/flash-old")));
    assert_eq!(asked, ["one", "two"]);
    gateway.refuse("two", 502, None);
    let (status, source, _) = gateway.ask("b").await;
    assert!((500..600).contains(&status), "{status}");
    assert_eq!(source, None);
}

#[tokio::test]
async fn a_source_without_the_model_gives_way_but_a_bad_request_does_not() {
    let gateway = Gateway::new().await;
    gateway.refuse("one", 404, None);
    assert_eq!(
        gateway.ask("a").await,
        from("two/flash-old", &["one", "two"])
    );
    gateway.refuse("one", 400, None);
    let (status, source, asked) = gateway.ask("b").await;
    assert_eq!((status, source), (400, None));
    assert_eq!(asked, ["one"]);
}

#[tokio::test]
async fn a_quota_refusal_stays_the_answer_when_the_other_source_lacks_the_model() {
    let gateway = Gateway::new().await;
    gateway.refuse("one", 429, Some(600));
    gateway.refuse("two", 404, None);
    let refused = gateway.send("a", json!({})).await;
    assert_eq!(refused.status(), 429);
    let wait: u64 = refused.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!((500..=600).contains(&wait), "{wait}");
    // The next request leaves `one` out before asking: same answer.
    let refused = gateway.send("a", json!({})).await;
    assert_eq!(refused.status(), 429);
    assert!(refused.headers().contains_key("retry-after"));
}

#[tokio::test]
async fn the_wait_counts_a_source_left_out_before_the_request() {
    let gateway = Gateway::new().await;
    gateway.refuse("one", 429, Some(300));
    assert_eq!(gateway.ask("a").await.0, 200);
    gateway.refuse("two", 429, Some(3600));
    let refused = gateway.send("a", json!({})).await;
    assert_eq!(refused.status(), 429);
    let wait: u64 = refused.headers()["retry-after"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(wait <= 300, "{wait}");
}

#[tokio::test]
async fn a_response_kept_by_one_source_is_never_continued_by_another() {
    let gateway = Gateway::new().await;
    let follow = async || {
        gateway
            .client
            .post(format!("{}/v1/responses", gateway.server.url))
            .header("x-session-id", "a")
            .json(&json!({"model":AUTO,"previous_response_id":"resp_1","input":"and then?"}))
            .send()
            .await
            .unwrap()
    };
    let refused = follow().await;
    assert_eq!(refused.status(), 400);
    let refused: Value = refused.json().await.unwrap();
    assert_eq!(refused["error"]["code"], "previous_response_not_found");
    assert_eq!(gateway.ask("a").await, from("one/flash", &["one"]));
    gateway.refuse("one", 429, Some(3600));
    assert_eq!(follow().await.status(), 429);
    assert_eq!(
        gateway.upstream.seen.lock().unwrap().last().unwrap().0,
        "one"
    );
}

#[tokio::test]
async fn a_streamed_answer_names_its_source() {
    let gateway = Gateway::new().await;
    gateway.refuse("one", 429, Some(3600));
    let response = gateway.send("a", json!({"stream":true})).await;
    assert_eq!(response.headers()["x-douane-source"], "two/flash-old");
    let text = response.text().await.unwrap();
    assert!(
        text.contains("\"content\":\"two\"") && text.contains("[DONE]"),
        "{text}"
    );
}

#[tokio::test]
async fn an_unknown_auto_model_reaches_no_provider() {
    let gateway = Gateway::new().await;
    gateway.state.config.write().await.settings.default_provider = Some("one".into());
    let refused = gateway
        .send("a", json!({"model":"auto/deepseek-flsh"}))
        .await;
    assert_eq!(refused.status(), 503);
    assert!(gateway.upstream.seen.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_websocket_turn_builds_on_an_answer_that_ended_with_an_empty_output() {
    let gateway = Gateway::new().await;
    let mut socket = gateway.socket().await;
    turn(&mut socket, json!({"model":"kept/flash","input":"hi"})).await;
    turn(
        &mut socket,
        json!({"model":"kept/flash","input":"and?","previous_response_id":"resp_1"}),
    )
    .await;
    let seen = gateway.upstream.seen.lock().unwrap();
    let sent = seen.last().unwrap().1["input"].to_string();
    assert!(sent.contains("first answer"), "{sent}");
}

type Socket =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Sends one turn and returns its `response.completed`.
async fn turn(socket: &mut Socket, mut request: Value) -> Value {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    request["type"] = json!("response.create");
    request["stream"] = json!(true);
    socket
        .send(Message::Text(request.to_string().into()))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Message::Text(text) = socket.next().await.unwrap().unwrap() {
                let event: Value = serde_json::from_str(&text).unwrap();
                assert_ne!(event["type"], "error", "{event}");
                if event["type"] == "response.completed" {
                    return event;
                }
            }
        }
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn a_websocket_conversation_changes_source_between_turns() {
    let gateway = Gateway::new().await;
    let mut socket = gateway.socket().await;
    for expected in ["one", "two"] {
        let last = turn(&mut socket, json!({"model":AUTO,"input":"hi"})).await;
        assert!(last.to_string().contains(expected), "{last}");
        gateway.refuse("one", 429, Some(3600));
    }
}

#[tokio::test]
async fn each_source_gets_a_body_it_accepts() {
    let gateway = Gateway::new().await;
    let sent = async |extra: Value| {
        assert_eq!(gateway.send("a", extra).await.status(), 200);
        gateway
            .upstream
            .seen
            .lock()
            .unwrap()
            .last()
            .unwrap()
            .1
            .clone()
    };
    let body = sent(json!({"thinking":{"type":"disabled"},"store":false})).await;
    assert_eq!(body["reasoning_effort"], "none");
    assert!(
        body.get("thinking").is_none() && body.get("store").is_none(),
        "{body}"
    );
    // `max` is not listed by this source: the highest one it has goes instead.
    let body = sent(json!({"thinking":{"type":"enabled"},"reasoning_effort":"max"})).await;
    assert_eq!(body["reasoning_effort"], "high");
    // A source named by the client keeps the client's own body.
    let direct =
        sent(json!({"model":"one/flash","thinking":{"type":"disabled"},"store":false})).await;
    assert_eq!(direct["thinking"], json!({"type":"disabled"}));
    assert_eq!(direct["store"], false);
}

#[tokio::test]
async fn the_catalog_lists_the_auto_model_with_the_sources_a_client_reaches() {
    let gateway = Gateway::new().await;
    let auto = async || {
        gateway
            .rows()
            .await
            .into_iter()
            .find(|row| row["id"] == AUTO)
    };
    let row = auto().await.unwrap();
    assert_eq!(row["name"], "DeepSeek Flash Auto");
    assert_eq!(row["owned_by"], "auto");
    assert_eq!(row["sources"], json!(["one/flash", "two/flash-old"]));
    assert_eq!(row["context_length"], 800);
    assert_eq!(row["thinking"]["levels"], json!(["none", "low", "high"]));
    // Switched off on the Models page, it is neither listed nor served, and a
    // refresh keeps it off.
    gateway.switch(AUTO, false).await;
    gateway.state.refresh_models().await;
    assert!(auto().await.is_none());
    assert_eq!(gateway.ask("a").await, (503, None, vec![]));
}

#[tokio::test]
async fn a_source_removed_from_the_dashboard_is_left_at_the_next_request() {
    let gateway = Gateway::new().await;
    assert_eq!(gateway.ask("a").await, from("one/flash", &["one"]));
    let (status, saved) = gateway
        .put(
            "deepseek-flash",
            json!({"name":" Flash ","models":["two/flash-old"]}),
        )
        .await;
    let row = json!({"id":"deepseek-flash","name":"Flash","models":["two/flash-old"]});
    assert_eq!((status, &saved["auto_model"]), (200, &row));
    assert_eq!(gateway.autos().await, json!({"auto_models":[row]}));
    // Even the conversation that `one` was answering.
    assert_eq!(gateway.ask("a").await, from("two/flash-old", &["two"]));
    gateway.refuse("two", 429, Some(60));
    assert_eq!(gateway.ask("new").await, (429, None, vec!["two".into()]));
    // Clients see the change without a catalog refresh.
    let rows = gateway.rows().await;
    let listed = rows.iter().find(|row| row["id"] == AUTO).unwrap();
    assert_eq!(listed["name"], "Flash");
    assert_eq!(listed["sources"], json!(["two/flash-old"]));
    // The removed source still answers under its own id.
    let direct = gateway.send("a", json!({"model":"one/flash"})).await;
    assert_eq!(direct.status(), 200);
    let direct: Value = direct.json().await.unwrap();
    assert_eq!(direct["choices"][0]["message"]["content"], "one");
}

#[tokio::test]
async fn sources_are_tried_in_the_order_the_dashboard_saved() {
    let gateway = Gateway::new().await;
    let models = json!(["two/flash-old", "paid/flash", "one/flash"]);
    let (status, _) = gateway
        .put("deepseek-flash", json!({"models":models}))
        .await;
    assert_eq!(status, 200);
    assert_eq!(gateway.ask("a").await, from("two/flash-old", &["two"]));
    gateway.refuse("two", 429, Some(3600));
    gateway.refuse("paid", 429, Some(3600));
    assert_eq!(
        gateway.ask("a").await,
        from("one/flash", &["two", "paid", "one"])
    );
}

#[tokio::test]
async fn auto_models_are_created_and_deleted_and_the_file_keeps_it() {
    let gateway = Gateway::new().await;
    let spare = json!({"model":"auto/spare"});
    assert_eq!(gateway.send("a", spare.clone()).await.status(), 503);
    let (status, _) = gateway
        .put("spare", json!({"name":"","models":["paid/flash"]}))
        .await;
    assert_eq!(status, 200);
    let answer = gateway.send("a", spare.clone()).await;
    assert_eq!(answer.headers()["x-douane-source"], "paid/flash");
    let saved = Config::load(&gateway.file()).unwrap().auto_models;
    assert_eq!(saved, gateway.state.config.read().await.auto_models);
    assert_eq!(
        saved["spare"],
        AutoModel {
            name: None,
            models: vec!["paid/flash".into()]
        }
    );
    // One created again under the same name does not start switched off.
    gateway.switch("auto/spare", false).await;
    assert_eq!(gateway.delete("spare").await, 204);
    assert_eq!(gateway.delete("spare").await, 404);
    assert_eq!(gateway.send("a", spare.clone()).await.status(), 503);
    assert!(
        !gateway
            .rows()
            .await
            .iter()
            .any(|row| row["id"] == "auto/spare")
    );
    let saved = Config::load(&gateway.file()).unwrap();
    assert_eq!(
        saved.auto_models.keys().collect::<Vec<_>>(),
        ["deepseek-flash"]
    );
    gateway.put("spare", json!({"models":["paid/flash"]})).await;
    assert_eq!(gateway.send("a", spare).await.status(), 200);
}

#[tokio::test]
async fn a_refused_edit_changes_neither_memory_nor_the_file() {
    let gateway = Gateway::new().await;
    let good = json!({"models":["two/flash-old","one/flash"]});
    assert_eq!(gateway.put("deepseek-flash", good).await.0, 200);
    let (before, file) = (
        gateway.autos().await,
        std::fs::read(gateway.file()).unwrap(),
    );
    for (name, body, reason) in [
        ("deepseek-flash", json!({"models":[]}), "1 to 16 sources"),
        (
            "deepseek-flash",
            json!({"name":"No sources"}),
            "1 to 16 sources",
        ),
        ("deepseek-flash", json!({"models":["flash"]}), "\"flash\""),
        (
            "deepseek-flash",
            json!({"models":["auto/deepseek-flash"]}),
            "auto/deepseek-flash",
        ),
        (
            "deepseek-flash",
            json!({"models":["antigravity/gemini-3.8-flash"]}),
            "Gemini API",
        ),
        (
            "deepseek-flash",
            json!({"models":["one/flash","one/flash"]}),
            "twice",
        ),
        ("deepseek-flash", json!({"models":"one/flash"}), "models"),
        (
            "deepseek-flash",
            json!({"models":["one/flash"],"weight":2}),
            "weight",
        ),
        (
            "deepseek-flash",
            json!({"name":"x".repeat(81),"models":["one/flash"]}),
            "80 characters",
        ),
        ("a%2Fb", json!({"models":["one/flash"]}), "without a slash"),
        ("%20", json!({"models":["one/flash"]}), "1 to 80 characters"),
    ] {
        let (status, refused) = gateway.put(name, body.clone()).await;
        assert_eq!(status, 400, "{name} {body}: {refused}");
        let message = refused["error"]["message"].as_str().unwrap();
        assert!(message.contains(reason), "{body}: {message}");
    }
    // The guard of the other management writes covers this one.
    let foreign = gateway
        .admin(Method::DELETE, "/auto-models/deepseek-flash")
        .header("origin", "https://elsewhere.example")
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), 403);
    assert_eq!(gateway.autos().await, before);
    assert_eq!(std::fs::read(gateway.file()).unwrap(), file);
    assert_eq!(gateway.ask("a").await, from("two/flash-old", &["two"]));
}

#[test]
fn the_configuration_refuses_an_auto_model_without_usable_sources() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("douane.toml");
    let load = |models: &str| {
        std::fs::write(
            &path,
            format!("[auto_models.deepseek-flash]\nmodels = {models}\n"),
        )
        .unwrap();
        Config::load(&path)
    };
    let config = load(r#"["one/flash"]"#).unwrap();
    assert_eq!(
        config.auto_sources(AUTO),
        Some(["one/flash".to_owned()].as_slice())
    );
    assert_eq!(config.auto_sources("other/deepseek-flash"), None);
    // The dashboard rewrites the file: the section must survive it.
    std::fs::write(&path, toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(Config::load(&path).unwrap().auto_models, config.auto_models);
    for refused in [
        "[]",
        r#"["flash"]"#,
        r#"["auto/other"]"#,
        r#"["one/"]"#,
        // Another name of `opencode_go`, and a provider only the Gemini API serves.
        r#"["opencode-go/flash"]"#,
        r#"["antigravity/gemini-3.8-flash"]"#,
    ] {
        assert!(load(refused).is_err(), "{refused} was accepted");
    }
}
