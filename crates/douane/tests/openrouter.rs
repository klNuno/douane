//! OpenRouter routes offer provider sorting as speed tiers: `priority` sends
//! the base model with `:nitro`, `flex` with `:floor`. Against a loopback
//! upstream that answers for the `openrouter.ai` host in this test's client.
use std::sync::{Arc, Mutex};

use axum::{
    Json, Router,
    body::Bytes,
    extract::State,
    routing::{get, post},
};
use douane::{settings::Config, state::AppState};
use serde_json::{Value, json};
use tokio::{net::TcpListener, task::JoinHandle};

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
    let task = tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });
    Server { url, task }
}

fn row(id: &str) -> Value {
    json!({"id":id,"name":id,"context_length":200000,
        "architecture":{"input_modalities":["text"],"output_modalities":["text"]}})
}

/// The upstream's chat bodies, in order.
type Seen = Arc<Mutex<Vec<Value>>>;

struct Gateway {
    server: Server,
    client: reqwest::Client,
    seen: Seen,
    _upstream: Server,
    _state: Arc<AppState>,
    _directory: tempfile::TempDir,
}

impl Gateway {
    async fn new() -> Self {
        let seen = Seen::default();
        let upstream = serve(
            Router::new()
                .route(
                    "/api/v1/models",
                    get(|| async {
                        Json(json!({"data":[
                            row("vendor/model"),
                            row("vendor/model:free"),
                            row("vendor/model:batch"),
                        ]}))
                    }),
                )
                .route(
                    "/api/v1/chat/completions",
                    post(|State(seen): State<Seen>, body: Bytes| async move {
                        let body: Value = serde_json::from_slice(&body).unwrap();
                        seen.lock().unwrap().push(body.clone());
                        Json(
                            json!({"id":"c1","object":"chat.completion","model":body["model"],
                            "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},
                                "finish_reason":"stop"}],
                            "usage":{"prompt_tokens":3,"completion_tokens":1}}),
                        )
                    }),
                )
                .with_state(seen.clone()),
        )
        .await;
        let address: std::net::SocketAddr =
            upstream.url.trim_start_matches("http://").parse().unwrap();
        let directory = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("accounts");
        config.server.database = directory.path().join("calls.sqlite");
        let mut state = AppState::new(config, None).unwrap();
        Arc::get_mut(&mut state).unwrap().client = reqwest::Client::builder()
            .no_proxy()
            .resolve("openrouter.ai", address)
            .build()
            .unwrap();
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
                json!({"type":"openai_compatible","route":"openrouter",
                    "base_url":format!("http://openrouter.ai:{}/api/v1", address.port()),
                    "api_key":"fixture-key","dialect":"chat"}),
                None,
            )
            .await
            .unwrap();
        state.refresh_models().await;
        let server = serve(douane::router(state.clone())).await;
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(5))
            .default_headers(
                [(
                    reqwest::header::AUTHORIZATION,
                    format!("Bearer {key}").parse().unwrap(),
                )]
                .into_iter()
                .collect(),
            )
            .build()
            .unwrap();
        Self {
            server,
            client,
            seen,
            _upstream: upstream,
            _state: state,
            _directory: directory,
        }
    }

    async fn rows(&self) -> Vec<Value> {
        let listing: Value = self
            .client
            .get(format!("{}/v1/models", self.server.url))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        listing["data"].as_array().unwrap().clone()
    }

    /// Posts `body` and returns what the upstream received.
    async fn sent(&self, path: &str, body: Value) -> Value {
        let response = self
            .client
            .post(format!("{}{path}", self.server.url))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status();
        assert_eq!(status, 200, "{}", response.text().await.unwrap());
        self.seen.lock().unwrap().pop().unwrap()
    }
}

#[tokio::test]
async fn base_chat_rows_offer_provider_sorting_and_batch_rows_leave() {
    let gateway = Gateway::new().await;
    let rows = gateway.rows().await;
    let ids: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
    assert_eq!(
        ids,
        ["openrouter/vendor/model", "openrouter/vendor/model:free"],
        "a :batch row is not a model a chat can name"
    );
    let base = &rows[0];
    assert_eq!(
        base["capabilities"]["speed"],
        json!({"default":"standard","options":[
            {"id":"standard","label":"Standard"},
            {"id":"priority","label":"Fast","description":"Fastest providers first (OpenRouter :nitro)"},
            {"id":"flex","label":"Economy","description":"Cheapest providers first (OpenRouter :floor)"}
        ]})
    );
    assert_eq!(
        base["service_tiers"],
        json!([
            {"id":"priority","name":"Fast","description":"Fastest providers first (OpenRouter :nitro)"},
            {"id":"flex","name":"Economy","description":"Cheapest providers first (OpenRouter :floor)"}
        ])
    );
    assert!(base.get("additional_speed_tiers").is_none());
    let free = &rows[1];
    assert!(free["capabilities"].get("speed").is_none(), "{free}");
    assert!(free.get("service_tiers").is_none(), "{free}");
}

#[tokio::test]
async fn a_chat_completions_tier_becomes_the_model_suffix() {
    let gateway = Gateway::new().await;
    let chat = |tier: Option<&str>| {
        let mut body = json!({"model":"openrouter/vendor/model",
            "messages":[{"role":"user","content":"hi"}]});
        if let Some(tier) = tier {
            body["service_tier"] = json!(tier);
        }
        body
    };
    for (tier, model) in [
        (Some("priority"), "vendor/model:nitro"),
        (Some("fast"), "vendor/model:nitro"),
        (Some("flex"), "vendor/model:floor"),
        (None, "vendor/model"),
    ] {
        let sent = gateway.sent("/v1/chat/completions", chat(tier)).await;
        assert_eq!(sent["model"], model, "{tier:?}");
        assert!(sent.get("service_tier").is_none(), "{sent}");
    }
    // A tier the row does not advertise changes nothing and fails nothing.
    let mut free = chat(Some("priority"));
    free["model"] = json!("openrouter/vendor/model:free");
    let sent = gateway.sent("/v1/chat/completions", free).await;
    assert_eq!(sent["model"], "vendor/model:free");
}

#[tokio::test]
async fn a_responses_tier_becomes_the_model_suffix() {
    let gateway = Gateway::new().await;
    let sent = gateway
        .sent(
            "/v1/responses",
            json!({"model":"openrouter/vendor/model","input":"hi","service_tier":"flex"}),
        )
        .await;
    assert_eq!(sent["model"], "vendor/model:floor");
    assert!(sent.get("service_tier").is_none(), "{sent}");
}

#[tokio::test]
async fn a_messages_fast_speed_becomes_the_nitro_suffix() {
    let gateway = Gateway::new().await;
    let sent = gateway
        .sent(
            "/v1/messages",
            json!({"model":"openrouter/vendor/model","max_tokens":16,"speed":"fast",
                "messages":[{"role":"user","content":"hi"}]}),
        )
        .await;
    assert_eq!(sent["model"], "vendor/model:nitro");
    assert!(sent.get("speed").is_none(), "{sent}");
}
