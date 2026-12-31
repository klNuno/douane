//! API-key routes take the facts their own listing leaves out (effort levels,
//! limits, readable names) from a models.dev catalog, against loopback
//! upstreams and a synthetic catalog file: never the network.
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use axum::{
    Json, Router,
    body::Bytes,
    extract::{OriginalUri, State},
    http::StatusCode,
    response::{IntoResponse, Response},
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

#[derive(Default)]
struct Upstream {
    /// Chat bodies received, probes included.
    seen: Mutex<Vec<Value>>,
    /// The account's monthly budget is spent: every Chat call answers 402,
    /// as Mistral did on 2026-12-14 for the probe too.
    spent: AtomicBool,
    rows: Mutex<Vec<Value>>,
}

async fn chat(
    State(upstream): State<Arc<Upstream>>,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let body: Value = serde_json::from_slice(&body).unwrap();
    upstream.seen.lock().unwrap().push(body.clone());
    if upstream.spent.load(Ordering::SeqCst) {
        return (
            StatusCode::PAYMENT_REQUIRED,
            Json(json!({"object":"error","message":"Monthly API limit reached. It resets at 2027-01-01 00:00 UTC.",
                "type":"billing_api_budget_exhausted","code":"2303","raw_status_code":402})),
        )
            .into_response();
    }
    let supported = ["none", "low", "high", "xhigh", "max"];
    if body["model"] == "deepseek-v4-1-flash-1017"
        && let Some(effort) = body["reasoning_effort"].as_str()
        && !supported.contains(&effort)
    {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"object":"error","message":format!(
                "reasoning_effort '{effort}' is not supported for this model; supported values: ['none', 'low', 'high', 'xhigh', 'max']")})),
        )
            .into_response();
    }
    if body["messages"].as_array().is_none_or(Vec::is_empty) {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({"object":"error","message":"Conversation must have at least one message"})),
        )
            .into_response();
    }
    let _ = uri;
    Json(json!({"id":"c1","object":"chat.completion","model":body["model"],
        "choices":[{"index":0,"message":{"role":"assistant","content":"ok"},"finish_reason":"stop"}],
        "usage":{"prompt_tokens":3,"completion_tokens":1}}))
    .into_response()
}

async fn upstream(rows: Vec<Value>) -> (Server, Arc<Upstream>) {
    let upstream = Arc::new(Upstream {
        rows: Mutex::new(rows),
        ..Default::default()
    });
    let server = serve(
        Router::new()
            .route(
                "/v1/models",
                get(|State(upstream): State<Arc<Upstream>>| async move {
                    Json(json!({"object":"list","data":upstream.rows.lock().unwrap().clone()}))
                }),
            )
            .route("/v1/chat/completions", post(chat))
            .with_state(upstream.clone()),
    )
    .await;
    (server, upstream)
}

fn effort(values: &[&str]) -> Value {
    json!([{"type":"effort","values":values}])
}

/// A models.dev catalog in its own format: providers by id, each with its
/// OpenAI-compatible base URL when it has one, and models by upstream id.
fn catalog(mistral_api: &str) -> Value {
    json!({
        "fixture-mistral": {"id":"fixture-mistral","name":"Fixture Mistral","api":mistral_api,"models":{
            "deepseek-v4-1-flash-1017": {"id":"deepseek-v4-1-flash-1017","name":"DeepSeek V4.1 Flash",
                "reasoning":true,"reasoning_options":effort(&["none","low","high","max"]),
                "modalities":{"input":["text","image"],"output":["text"]},"limit":{"context":1048576,"output":128000}},
            "codestral-latest": {"id":"codestral-latest","name":"Codestral","reasoning":false,
                "modalities":{"input":["text"],"output":["text"]},"limit":{"context":256000,"output":4096}},
            "voxtral-mini-tts-latest": {"id":"voxtral-mini-tts-latest","name":"Voxtral Mini TTS","type":"speech",
                "reasoning":false,"modalities":{"input":["text"],"output":["audio"]},"limit":{"context":0,"output":0}},
            "mistral-large-latest": {"id":"mistral-large-latest","name":"Mistral Large","reasoning":true,
                "reasoning_options":effort(&["low","medium","high"]),
                "modalities":{"input":["text"],"output":["text"]},"limit":{"context":1048576,"output":262144}}
        }},
        "opencode-go": {"id":"opencode-go","name":"OpenCode Go","api":"https://opencode.ai/inference/go/openai/v1","models":{
            "deepseek-v4.1-flash": {"id":"deepseek-v4.1-flash","name":"DeepSeek V4.1 Flash","reasoning":true,
                "reasoning_options":effort(&["low","high","max"]),
                "modalities":{"input":["text","image"],"output":["text"]},"limit":{"context":1000000,"output":384000}},
            "longcat-2.5-free": {"id":"longcat-2.5-free","name":"LongCat 2.5 Free","reasoning":true,
                "reasoning_options":[{"type":"toggle"}],
                "modalities":{"input":["text"],"output":["text"]},"limit":{"context":1000000,"output":262144}}
        }}
    })
}

struct Gateway {
    state: Arc<AppState>,
    server: Server,
    client: reqwest::Client,
    _directory: tempfile::TempDir,
}

impl Gateway {
    async fn new(account: Value, catalog: Option<Value>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        if let Some(catalog) = catalog {
            std::fs::write(
                directory.path().join("models.dev.json"),
                serde_json::to_vec(&catalog).unwrap(),
            )
            .unwrap();
        }
        let mut config = Config::default();
        config.server.auth_dir = directory.path().join("accounts");
        config.server.database = directory.path().join("calls.sqlite");
        let state = AppState::new(config, None).unwrap();
        let (_, key) = state
            .clients
            .create(douane::clients::ClientPatch {
                name: Some("tests".into()),
                ..Default::default()
            })
            .unwrap();
        state.accounts.import(account, None).await.unwrap();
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
            state,
            server,
            client,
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

    async fn row(&self, id: &str) -> Value {
        self.rows()
            .await
            .into_iter()
            .find(|row| row["id"] == id)
            .unwrap_or_else(|| panic!("{id} is not listed"))
    }

    async fn post(&self, path: &str, body: Value) -> (u16, Value) {
        let response = self
            .client
            .post(format!("{}{path}", self.server.url))
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = response.status().as_u16();
        (status, response.json().await.unwrap_or(Value::Null))
    }
}

fn mistral_rows() -> Vec<Value> {
    let caps = |chat: bool, reasoning: bool| json!({"completion_chat":chat,"reasoning":reasoning});
    vec![
        json!({"id":"deepseek-v4-1-flash-1017","name":"deepseek-v4-1-flash-1017",
            "max_context_length":1048576,"capabilities":caps(true, true)}),
        json!({"id":"codestral-latest","name":"codestral-2508","aliases":["codestral-2508"],
            "max_context_length":256000,"capabilities":caps(true, false)}),
        json!({"id":"mistral-embed","name":"mistral-embed","capabilities":caps(false, false)}),
        json!({"id":"mistral-ocr-latest","name":"mistral-ocr-latest","capabilities":caps(false, false)}),
        json!({"id":"voxtral-mini-tts-latest"}),
        json!({"id":"mistral-large-latest","capabilities":{"completion_chat":true}}),
        json!({"id":"house-model"}),
    ]
}

fn endpoint(base: &str) -> Value {
    json!({"type":"openai_compatible","route":"mistral","base_url":format!("{base}/v1"),
        "api_key":"fixture-key","dialect":"chat"})
}

#[tokio::test]
async fn a_compatible_endpoint_takes_efforts_limits_and_names_from_the_catalog() {
    let (server, upstream) = upstream(mistral_rows()).await;
    // The account's budget is spent while the catalog is first read: the
    // probe learns nothing, and must not hold that as the model's answer.
    upstream.spent.store(true, Ordering::SeqCst);
    let gateway = Gateway::new(
        endpoint(&server.url),
        Some(catalog(&format!("{}/v1/", server.url))),
    )
    .await;
    let ids: Vec<String> = gateway
        .rows()
        .await
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    for gone in [
        "mistral/mistral-embed",
        "mistral/mistral-ocr-latest",
        "mistral/voxtral-mini-tts-latest",
    ] {
        assert!(!ids.contains(&gone.to_owned()), "{gone} cannot chat");
    }

    let deepseek = gateway.row("mistral/deepseek-v4-1-flash-1017").await;
    assert_eq!(
        deepseek["thinking"]["levels"],
        json!(["none", "low", "high", "max"])
    );
    assert_eq!(
        deepseek["capabilities"]["effort"]["levels"],
        json!(["none", "low", "high", "max"])
    );
    assert_eq!(deepseek["name"], "DeepSeek V4.1 Flash");
    assert_eq!(deepseek["context_length"], 1048576);
    assert_eq!(deepseek["max_output_tokens"], 128000);

    let codestral = gateway.row("mistral/codestral-latest").await;
    assert_eq!(codestral["name"], "Codestral");
    assert_eq!(codestral["context_length"], 256000);
    assert_eq!(codestral["max_output_tokens"], 4096);
    assert_eq!(codestral["reasoning_efforts"], json!([]));
    assert_eq!(codestral["capabilities"]["effort"], json!(false));

    let large = gateway.row("mistral/mistral-large-latest").await;
    assert_eq!(
        large["thinking"]["levels"],
        json!(["low", "medium", "high"])
    );
    assert_eq!(large["context_length"], 1048576);
    assert_eq!(large["max_output_tokens"], 262144);
    assert_eq!(large["name"], "Mistral Large");

    // A model the catalog does not know stays as its listing says.
    let house = gateway.row("mistral/house-model").await;
    assert!(house["thinking"].is_null());
    assert!(house["reasoning_efforts"].is_null());
    assert!(house.get("capabilities").is_none());
    assert!(house["context_length"].is_null());
    assert_eq!(house["name"], "house-model");

    // Once the budget is back, a refresh asked by hand probes again, and what
    // the endpoint names wins over the catalog.
    upstream.spent.store(false, Ordering::SeqCst);
    gateway.state.forget_probe_refusals();
    gateway.state.refresh_models().await;
    let deepseek = gateway.row("mistral/deepseek-v4-1-flash-1017").await;
    assert_eq!(
        deepseek["thinking"]["levels"],
        json!(["none", "low", "high", "xhigh", "max"])
    );
}

#[tokio::test]
async fn the_listing_limit_wins_and_an_unlisted_endpoint_still_takes_catalog_facts() {
    // OpenRouter names its output cap under `top_provider`, others at the
    // top level: either one beats the catalog's 4096.
    let (server, _upstream) = upstream(vec![
        json!({"id":"codestral-latest","max_output_tokens":768}),
        json!({"id":"mistral-large-latest","top_provider":{"max_completion_tokens":1024}}),
    ])
    .await;
    let gateway = Gateway::new(
        endpoint(&server.url),
        Some(catalog(&format!("{}/v1/", server.url))),
    )
    .await;
    assert_eq!(
        gateway.row("mistral/codestral-latest").await["max_output_tokens"],
        768
    );
    assert_eq!(
        gateway.row("mistral/mistral-large-latest").await["max_output_tokens"],
        1024
    );

    // An endpoint without a listing serves the models its account names:
    // they take the catalog's facts, and one that cannot chat leaves.
    let unlisted = serve(Router::new()).await;
    let mut account = endpoint(&unlisted.url);
    account["models"] = json!(["deepseek-v4-1-flash-1017", "voxtral-mini-tts-latest"]);
    let gateway = Gateway::new(account, Some(catalog(&format!("{}/v1", unlisted.url)))).await;
    let rows = gateway.rows().await;
    let ids: Vec<&str> = rows.iter().filter_map(|row| row["id"].as_str()).collect();
    assert_eq!(ids, ["mistral/deepseek-v4-1-flash-1017"]);
    assert_eq!(rows[0]["name"], "DeepSeek V4.1 Flash");
    assert_eq!(rows[0]["max_output_tokens"], 128000);
    assert_eq!(
        rows[0]["thinking"]["levels"],
        json!(["none", "low", "high", "max"])
    );
}

#[tokio::test]
async fn without_a_catalog_only_rows_that_cannot_chat_leave() {
    let (server, _upstream) = upstream(mistral_rows()).await;
    let gateway = Gateway::new(endpoint(&server.url), None).await;
    let ids: Vec<String> = gateway
        .rows()
        .await
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(!ids.contains(&"mistral/mistral-embed".to_owned()));
    assert!(ids.contains(&"mistral/voxtral-mini-tts-latest".to_owned()));
    let codestral = gateway.row("mistral/codestral-latest").await;
    // The endpoint itself says the model does not reason.
    assert_eq!(codestral["capabilities"]["effort"], json!(false));
    assert_eq!(codestral["name"], "codestral-2508");
}

#[tokio::test]
async fn opencode_go_embedding_rows_leave_by_their_own_modalities() {
    // OpenCode Go's listing marks its models with `type` and
    // `modalities.output`; models.dev has no entry for these.
    let (server, _upstream) = upstream(vec![
        json!({"id":"deepseek-v4.1-flash","object":"model","type":"chat",
            "modalities":{"input":["text"],"output":["text"]}}),
        json!({"id":"text-embedding-3-small","object":"model","type":"embedding",
            "modalities":{"input":["text"],"output":["embedding"]}}),
        json!({"id":"qwen3-embedding-8b","object":"model","type":"embedding",
            "modalities":{"input":["text"],"output":["embedding"]}}),
    ])
    .await;
    let gateway = Gateway::new(
        json!({"provider":"opencode_go","access_token":"fixture-go-key","base_url":server.url}),
        None,
    )
    .await;
    let ids: Vec<String> = gateway
        .rows()
        .await
        .iter()
        .map(|row| row["id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(ids, ["opencode_go/deepseek-v4.1-flash"]);
}

/// Every Chat body the upstream received for `model`, probes left out.
fn efforts(upstream: &Upstream, model: &str) -> Vec<Value> {
    upstream
        .seen
        .lock()
        .unwrap()
        .iter()
        .filter(|body| {
            body["model"] == model && body["messages"].as_array().is_some_and(|m| !m.is_empty())
        })
        .map(|body| body.get("reasoning_effort").cloned().unwrap_or(Value::Null))
        .collect()
}

#[tokio::test]
async fn opencode_go_efforts_reach_the_upstream_from_every_client_kind() {
    let (server, upstream) = upstream(vec![
        json!({"id":"deepseek-v4.1-flash","object":"model"}),
        json!({"id":"longcat-2.5-free","object":"model"}),
    ])
    .await;
    let gateway = Gateway::new(
        json!({"provider":"opencode_go","access_token":"fixture-go-key","base_url":server.url}),
        Some(catalog("https://unused.invalid/v1")),
    )
    .await;
    let row = gateway.row("opencode_go/deepseek-v4.1-flash").await;
    assert_eq!(row["thinking"]["levels"], json!(["low", "high", "max"]));
    assert_eq!(row["context_length"], 1000000);
    assert_eq!(row["max_output_tokens"], 384000);
    assert_eq!(row["name"], "DeepSeek V4.1 Flash");
    assert_eq!(
        row["reasoning_efforts"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["value"].clone())
            .collect::<Vec<_>>(),
        [json!("max"), json!("high"), json!("low")]
    );
    // A toggle without effort values gives no effort list.
    let longcat = gateway.row("opencode_go/longcat-2.5-free").await;
    assert!(longcat["thinking"].is_null());
    assert_eq!(longcat["context_length"], 1000000);

    let model = "opencode_go/deepseek-v4.1-flash";
    let hi = json!([{"role":"user","content":"hi"}]);
    // OpenCode: Chat Completions, its own value untouched.
    let (status, body) = gateway
        .post(
            "/v1/chat/completions",
            json!({"model":model,"messages":hi,"reasoning_effort":"max"}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    // Claude Code: Messages, `medium` is not listed and takes the next one up.
    let (status, body) = gateway
        .post(
            "/v1/messages",
            json!({"model":model,"max_tokens":16,"messages":hi,"output_config":{"effort":"medium"}}),
        )
        .await;
    assert_eq!(status, 200, "{body}");
    // Codex: Responses, `medium` and `xhigh` take the next listed level.
    for effort in ["medium", "xhigh", "low"] {
        let (status, body) = gateway
            .post(
                "/v1/responses",
                json!({"model":model,"input":"hi","reasoning":{"effort":effort}}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(
        efforts(&upstream, "deepseek-v4.1-flash"),
        [
            json!("max"),
            json!("high"),
            json!("high"),
            json!("max"),
            json!("low")
        ]
    );
}

#[tokio::test]
async fn an_unlisted_reseller_takes_the_efforts_most_providers_give_its_model() {
    // OpenDesign says only `supports_reasoning` and refuses every probe with
    // a message that names no level.
    let (server, upstream) = upstream(vec![
        json!({"id":"deepseek-v4.1-flash-1214","supports_reasoning":true}),
        json!({"id":"split-model","supports_reasoning":true}),
        json!({"id":"silent-model"}),
    ])
    .await;
    let model = |efforts: &[&str]| json!({"reasoning":true,"reasoning_options":effort(efforts)});
    let gateway = Gateway::new(
        json!({"type":"openai_compatible","route":"opendesign","base_url":format!("{}/v1", server.url),
            "api_key":"fixture-key","dialect":"chat"}),
        Some(json!({
            "a": {"api":"https://a.invalid/v1","models":{
                "deepseek-v4.1-flash-1214": model(&["low","high","max"]),
                "split-model": model(&["low","high"]),
                "silent-model": model(&["low","high"])}},
            "b": {"api":"https://b.invalid/v1","models":{
                "deepseek-v4.1-flash-1214": model(&["low","high","max"]),
                "split-model": model(&["none","high"])}},
            "c": {"api":"https://c.invalid/v1","models":{
                "deepseek-v4.1-flash-1214": model(&["none","low","high","max"])}}
        })),
    )
    .await;
    let row = gateway.row("opendesign/deepseek-v4.1-flash-1214").await;
    assert_eq!(row["thinking"]["levels"], json!(["low", "high", "max"]));
    // No list held by more than half of the providers: no levels.
    assert!(gateway.row("opendesign/split-model").await["thinking"].is_null());
    // A row that does not say its model reasons keeps what it lists.
    assert!(gateway.row("opendesign/silent-model").await["thinking"].is_null());

    let hi = json!([{"role":"user","content":"hi"}]);
    for wanted in ["max", "medium"] {
        let (status, body) = gateway
            .post(
                "/v1/messages",
                json!({"model":"opendesign/deepseek-v4.1-flash-1214","max_tokens":16,
                    "messages":hi,"output_config":{"effort":wanted}}),
            )
            .await;
        assert_eq!(status, 200, "{body}");
    }
    assert_eq!(
        efforts(&upstream, "deepseek-v4.1-flash-1214"),
        [json!("max"), json!("high")]
    );
}
